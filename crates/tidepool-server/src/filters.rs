//! A dashboard's filters, as a session sees them (plan §5.3, §5.6): each
//! value's or tree node's state under the selection, its rows or measure,
//! and the window of them the viewer has scrolled or searched to.
//!
//! Qlik's rule throughout: a field's own selection doesn't narrow its
//! alternatives, so states, rows and measures are computed under every
//! *other* field's selection.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use serde_json::Value as Json;
use tidepool_engine::hierarchy::Hierarchy;
use tidepool_engine::{Condition, Dim, Query, QueryError, ResultSet, Selection};
use tidepool_expr::Scalar;
use tidepool_model::ir::{FieldRef, Filter};
use tidepool_protocol::live::{ChosenNode, FilterFrame, FilterValue, TreeNode, ValueState};
use tidepool_store::Snapshot;

use crate::AppState;
use crate::query::json;

/// One filter's window: where a list is scrolled to, and what it's
/// searched for.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Window {
    pub offset: usize,
    pub limit: usize,
    pub search: Option<String>,
}

impl Default for Window {
    fn default() -> Self {
        Self {
            offset: 0,
            limit: 100,
            search: None,
        }
    }
}

/// How a value is told apart in maps and sets: the same in every frame.
pub(crate) fn token(value: &Scalar) -> String {
    format!("{value:?}")
}

/// A list filter's window.
///
/// # Errors
/// The field or its measure can't be computed.
pub(crate) fn list(
    state: &AppState,
    snapshot: &Snapshot,
    filter: &Filter,
    name: String,
    selection: &Selection,
    window: &Window,
) -> Result<FilterFrame, QueryError> {
    let at = &filter.field;
    let all = state.engine.values(snapshot, at, &Selection::default())?;
    let (others, own) = without(selection, at);
    let possible = if others.0.is_empty() {
        Arc::clone(&all)
    } else {
        state.engine.values(snapshot, at, &others)?
    };
    let measures = measures(state, snapshot, filter, &others, None)?;
    let selected: BTreeSet<String> = match &own {
        Some(Condition::In(values)) => values.iter().map(token).collect(),
        _ => BTreeSet::new(),
    };
    let in_range = |value: &Scalar| match &own {
        Some(condition @ Condition::Range { .. }) => condition.matches(value),
        _ => false,
    };
    // a list can have a million values and show a hundred: everything about
    // a value but whether it matches is worked out in the window only
    let shown = |value: &Scalar| {
        let rows = find(&possible, |(v, _)| v, value).map(|(_, n)| *n);
        FilterValue {
            value: json(value),
            state: if selected.contains(&token(value)) || in_range(value) {
                ValueState::Selected
            } else if rows.is_some() {
                ValueState::Possible
            } else {
                ValueState::Excluded
            },
            rows: rows.unwrap_or(0),
            measure: measures.as_ref().map(|m| measured(m, value)),
        }
    };
    let window_of = |values: &mut dyn Iterator<Item = &Scalar>| -> Vec<FilterValue> {
        values
            .skip(window.offset)
            .take(window.limit)
            .map(shown)
            .collect()
    };
    let (total, values) = match &window.search {
        None => (all.len(), window_of(&mut all.iter().map(|(v, _)| v))),
        Some(search) => {
            let search = search.to_lowercase();
            let found: Vec<&Scalar> = all
                .iter()
                .map(|(v, _)| v)
                .filter(|v| matches(Some(&search), &json(v)))
                .collect();
            (found.len(), window_of(&mut found.iter().copied()))
        }
    };
    Ok(FilterFrame {
        field: name,
        total,
        offset: window.offset,
        values,
        nodes: Vec::new(),
        chosen: Vec::new(),
    })
}

/// The item whose value (its `key`) is `value`, in items sorted by it as
/// the engine sorts.
fn find<'a, T>(sorted: &'a [T], key: impl Fn(&T) -> &Scalar, value: &Scalar) -> Option<&'a T> {
    let from = sorted.partition_point(|item| key(item).sort_cmp(value).is_lt());
    // values can be different and yet sort as equals (0.0 and -0.0)
    let wanted = token(value);
    sorted[from..]
        .iter()
        .take_while(|item| key(item).sort_cmp(value).is_eq())
        .find(|item| token(key(item)) == wanted)
}

/// A value's measure in an answer of [`measures`]: null when it has none.
fn measured(measures: &ResultSet, value: &Scalar) -> Json {
    find(&measures.rows, |row| &row[0], value).map_or(Json::Null, |row| json(&row[1]))
}

/// A tree filter's window: the visible nodes, depth first. A node's
/// children are visible when it is `open`; while searching, every match
/// and the nodes above it are.
///
/// # Errors
/// The field isn't a hierarchy, or its measure can't be computed.
pub(crate) fn tree(
    state: &AppState,
    snapshot: &Snapshot,
    filter: &Filter,
    name: String,
    selection: &Selection,
    window: &Window,
    open: &BTreeSet<String>,
) -> Result<FilterFrame, QueryError> {
    let at = &filter.field;
    let tree = state
        .engine
        .hierarchy(snapshot, at)?
        .ok_or_else(|| QueryError(format!("`{name}` isn't a hierarchy")))?;
    let nodes = tree.nodes();
    let (others, own) = without(selection, at);

    // the nodes that pass the other fields' selections, rolled up: a node
    // is possible when it or anything below it passes
    let passing = state.engine.values(snapshot, at, &others)?;
    let mut rows: Vec<i64> = nodes
        .iter()
        .map(|n| i64::from(find(&passing, |(v, _)| v, &n.key).is_some()))
        .collect();
    let selected: Vec<bool> = nodes
        .iter()
        .map(|n| own.as_ref().is_some_and(|c| c.matches(&n.key)))
        .collect();
    let mut holds = vec![false; nodes.len()];
    for i in (0..nodes.len()).rev() {
        if let Some(p) = nodes[i].parent {
            let p = p as usize;
            rows[p] += rows[i];
            holds[p] |= selected[i] || holds[i];
        }
    }
    let mut inside = vec![false; nodes.len()];
    for i in 0..nodes.len() {
        if let Some(p) = nodes[i].parent {
            let p = p as usize;
            inside[i] = selected[p] || inside[p];
        }
    }

    let search = window.search.as_ref().map(|s| s.to_lowercase());
    let visible = visible(&tree, open, search.as_deref());
    let shown: Vec<usize> = visible
        .iter()
        .copied()
        .skip(window.offset)
        .take(window.limit)
        .collect();

    // the measure per depth on screen: a ratio isn't the sum of the level
    // below, so each level is grouped by itself
    let depths: BTreeSet<u32> = shown.iter().map(|i| nodes[*i].depth).collect();
    let mut levels: BTreeMap<u32, Arc<ResultSet>> = BTreeMap::new();
    for depth in depths {
        if let Some(answer) = measures(state, snapshot, filter, &others, Some(depth))? {
            levels.insert(depth, answer);
        }
    }

    let tree_nodes = shown
        .iter()
        .map(|&i| {
            let node = &nodes[i];
            let key = token(&node.key);
            TreeNode {
                key: json(&node.key),
                label: json(&node.label),
                kind: (!node.kind.is_null()).then(|| json(&node.kind)),
                depth: node.depth,
                has_children: tree.subtree(i).len() > 1,
                open: search.is_some() || open.contains(&key),
                state: if selected[i] {
                    ValueState::Selected
                } else if rows[i] > 0 {
                    ValueState::Possible
                } else {
                    ValueState::Excluded
                },
                inside: inside[i],
                holds: holds[i],
                rows: rows[i],
                measure: levels.get(&node.depth).map(|m| measured(m, &node.key)),
            }
        })
        .collect();
    Ok(FilterFrame {
        field: name,
        total: visible.len(),
        offset: window.offset,
        values: Vec::new(),
        nodes: tree_nodes,
        chosen: chosen(&tree, own.as_ref()),
    })
}

/// The visible nodes, depth first: everything under open nodes, or every
/// match of `search` and the nodes above it.
fn visible(tree: &Hierarchy, open: &BTreeSet<String>, search: Option<&str>) -> Vec<usize> {
    let nodes = tree.nodes();
    let Some(search) = search else {
        let mut out = Vec::new();
        let mut i = 0;
        while i < nodes.len() {
            out.push(i);
            i = if open.contains(&token(&nodes[i].key)) {
                i + 1
            } else {
                tree.subtree(i).end
            };
        }
        return out;
    };
    let mut hit: Vec<bool> = nodes
        .iter()
        .map(|n| matches(Some(search), &json(&n.label)) || matches(Some(search), &json(&n.key)))
        .collect();
    for i in (0..nodes.len()).rev() {
        if hit[i]
            && let Some(p) = nodes[i].parent
        {
            hit[p as usize] = true;
        }
    }
    (0..nodes.len()).filter(|i| hit[*i]).collect()
}

/// The selected nodes, with the labels from their root down to them.
fn chosen(tree: &Hierarchy, own: Option<&Condition>) -> Vec<ChosenNode> {
    let Some(Condition::In(values)) = own else {
        return Vec::new();
    };
    values
        .iter()
        .map(|value| {
            let mut path = Vec::new();
            let mut at = tree.find(value);
            while let Some(i) = at {
                let node = &tree.nodes()[i];
                path.push(json(&node.label));
                at = node.parent.map(|p| p as usize);
            }
            if path.is_empty() {
                path.push(json(value));
            }
            path.reverse();
            ChosenNode {
                key: json(value),
                path,
            }
        })
        .collect()
}

/// `selection` without `at`'s own condition, and that condition.
fn without(selection: &Selection, at: &FieldRef) -> (Selection, Option<Condition>) {
    let mut others = selection.clone();
    let own = others.0.remove(at);
    (others, own)
}

/// Whether a value's text contains `search` (lowercase), or there's none.
fn matches(search: Option<&str>, value: &Json) -> bool {
    search.is_none_or(|s| {
        let text = match value {
            Json::String(text) => text.to_lowercase(),
            other => other.to_string(),
        };
        text.contains(s)
    })
}

/// The filter's measure under `others`, grouped by the field or, for a
/// tree, by each node's ancestor at `level`: rows of (value, measure),
/// sorted by value. `None` without a measure.
fn measures(
    state: &AppState,
    snapshot: &Snapshot,
    filter: &Filter,
    others: &Selection,
    level: Option<u32>,
) -> Result<Option<Arc<ResultSet>>, QueryError> {
    let Some(metric) = filter.measure else {
        return Ok(None);
    };
    let query = Query {
        dimensions: vec![Dim {
            level,
            ..Dim::of(filter.field.clone())
        }],
        metrics: vec![metric],
        selection: others.clone(),
        now: Some(state.clock.now()),
        ..Query::default()
    };
    // only what can change the answer: sessions that differ elsewhere
    // share it
    let relevant = tidepool_engine::relevant(snapshot, &query)?;
    state
        .engine
        .run(
            snapshot,
            &Query {
                selection: relevant,
                ..query
            },
        )
        .map(Some)
}
