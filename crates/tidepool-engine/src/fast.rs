//! The columnar fast path.
//!
//! The general executor (`exec`) decodes every value of every row into a
//! [`Scalar`]: always correct, never fast. This path handles the common shape
//! of a dashboard query with integers instead:
//!
//! - **values** are dictionary codes, 64-bit integers or floats, read from
//!   column buffers decoded once per segment;
//! - **relationships** are pre-resolved into arrays indexed by the anchor's
//!   foreign-key code (`code → target code / value`), so following one costs
//!   a single array read per row;
//! - **conditions and filters** on dictionary columns are evaluated once per
//!   distinct value (`code → pass`), then looked up per row;
//! - **groups** get dense ids when every dimension is a dictionary code and
//!   the combinations are few, and a small hash map otherwise.
//!
//! - **text searches** on plain string columns run over the segment's byte
//!   arena a morsel at a time (`crate::text`), their hits cached per segment.
//!
//! - **computed arguments** (`SUM(quantity * amount)`) are arithmetic over
//!   whole morsels (`crate::compute`).
//!
//! [`prepare`] decides whether a plan qualifies; anything it can't do (derived
//! fields over several columns, arguments other than arithmetic,
//! `SUM(DISTINCT …)`, plain-string columns read
//! for anything but a search) falls back to the general path. The oracle runs with the fast path both on and
//! off, so both stay checked against DuckDB.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

use rayon::prelude::*;
use roaring::{RoaringBitmap, RoaringTreemap};
use tidepool_config::types::ColumnType;
use tidepool_expr::eval::{Row, eval};
use tidepool_expr::ir::{AggFunc, Expr};
use tidepool_expr::temporal::{
    Part, Shift, date_from_days, days_from_date, trunc_date, trunc_micros,
};
use tidepool_expr::{Scalar, Type};
use tidepool_model::ir::{Model, TableId};
use tidepool_store::column::ColumnData;
use tidepool_store::dict::{DictSnapshot, DictValue};
use tidepool_store::store::{ColumnLayout, SegmentView, Snapshot, TableSnapshot};
use tidepool_store::value::{Storage, Value};

use crate::cache::{Caches, JoinColumn, Narrow, TextHits, Zone, Zones};
use crate::compute::{Column, Compute, Leaf};
use crate::derived::DerivedDict;
use crate::exec::scalar;
use crate::plan::{AnchorPlan, Target};
use crate::query::Condition;
use crate::text::Needle;

const MAX_DIMS: usize = 4;
/// Largest number of group combinations given dense ids.
const DENSE_LIMIT: usize = 1 << 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Codes,
    Ints,
    Floats,
    /// A plain string column: only searched (`Test::Text`), never decoded.
    Text,
}

/// How to read one access per anchor row.
struct Read<'s> {
    /// The anchor column read per row (the value itself, or the first
    /// foreign key of a path).
    column: usize,
    kind: Kind,
    /// Values reached through relationships, indexed by the anchor's
    /// foreign-key code (`column`).
    gathered: Option<Arc<Map>>,
    /// With caches, the gathered codes materialized per anchor segment.
    joined: Option<Vec<Arc<JoinColumn>>>,
    /// The value's type (a derived field's, which its column's isn't).
    ty: Type,
    /// A derived field's dictionary: codes read are base codes, mapped
    /// through it (already done in `gathered` maps).
    derived: Option<Arc<DerivedDict>>,
    /// The column the value finally comes from.
    layout: ColumnLayout,
    dict: Option<&'s DictSnapshot>,
    /// A time read moved by a `time_offset` (dates as days, timestamps as
    /// microseconds), applied as values are loaded.
    shift: Option<Shift>,
    /// Codes `column`'s dictionary has when it's a foreign key followed,
    /// NULL included.
    keys: usize,
}

impl Read<'_> {
    /// The value of a code this read produces.
    fn code_value(&self, code: u32) -> Scalar {
        match &self.derived {
            Some(derived) => derived
                .values
                .as_slice()
                .get(code as usize)
                .cloned()
                .unwrap_or(Scalar::Null),
            None => dict_value(&self.layout, self.dict, code),
        }
    }
}

fn kind_of(layout: &ColumnLayout) -> Option<Kind> {
    match (layout.dict.is_some(), layout.storage) {
        (true, _) => Some(Kind::Codes),
        (false, Storage::I64) => Some(Kind::Ints),
        (false, Storage::F64) => Some(Kind::Floats),
        (false, Storage::Str) => Some(Kind::Text),
        _ => None,
    }
}

/// Everything needed to run one anchor plan the fast way.
pub(crate) struct Prepared<'s> {
    reads: Vec<Read<'s>>,
    /// (read, truncation) per dimension.
    dims: Vec<(usize, Option<Part>)>,
    /// Per condition: its read, its test, and what it can skip by.
    conditions: Vec<(usize, Test, Bounds)>,
    aggs: Vec<Agg>,
    /// Dense group ids: the code space of each dimension.
    dense: Option<Vec<usize>>,
}

/// A condition or filter, ready for per-row use.
enum Test {
    /// Indexed by final dictionary code.
    Codes(Vec<bool>),
    /// Raw integers: an IN list or a half-open range.
    IntIn(HashSet<i64>),
    IntRange(Option<i64>, Option<i64>),
    Floats(Condition),
    /// A search of a plain string column, with its hits per anchor segment
    /// when the engine caches them.
    Text {
        needle: Arc<Needle>,
        hits: Option<Vec<Arc<TextHits>>>,
    },
}

/// What tells, without reading them, that no row of some segment or morsel
/// passes a condition on one of the anchor's own columns.
enum Bounds {
    None,
    /// Integers: the segment's min and max, and with caches each morsel's.
    Ints(Option<Vec<Arc<Zones>>>),
    /// The codes that pass, ascending, against the segment's min and max.
    Codes(Vec<u32>),
}

/// An IN list is compared with a zone's bounds value by value up to this
/// many; longer ones are left to the scan.
const SKIP_IN: usize = 64;

/// Whether no integer in `min..=max` passes `test`.
fn outside(test: &Test, (min, max): (i64, i64)) -> bool {
    match test {
        Test::IntRange(from, to) => from.is_some_and(|f| max < f) || to.is_some_and(|t| min >= t),
        Test::IntIn(set) => set.len() <= SKIP_IN && !set.iter().any(|v| (min..=max).contains(v)),
        _ => false,
    }
}

/// The smallest and largest non-NULL value.
fn bounds_of(values: &[i64], nulls: &[bool]) -> Zone {
    let (min, max) =
        values
            .iter()
            .zip(nulls)
            .fold((i64::MAX, i64::MIN), |(min, max), (v, null)| {
                if *null {
                    (min, max)
                } else {
                    (min.min(*v), max.max(*v))
                }
            });
    if min <= max {
        Zone::Between(min, max)
    } else {
        Zone::Nulls
    }
}

struct Agg {
    func: AggFunc,
    distinct: bool,
    /// The read it aggregates; `None` for `COUNT(*)` and computed arguments.
    arg: Option<usize>,
    /// Arithmetic over reads, computed for the rows that count.
    computed: Option<Compute>,
    /// The read `ARG_MAX`/`ARG_MIN` choose a row by.
    by: Option<usize>,
    /// FILTER over one dictionary-coded read: (read, pass by final code).
    filter: Option<(usize, Vec<bool>)>,
    ty: Type,
    /// A percentile's fraction, in millionths.
    fraction: Option<u32>,
}

/// `value` of `column_type` as a raw stored integer, rounded up: so
/// `raw >= ceil(v)` ⇔ `value >= v` and `raw < ceil(v)` ⇔ `value < v`.
/// Also says whether the conversion was exact (for IN lists).
fn raw_ceil(value: &Scalar, column_type: ColumnType) -> Option<(i64, bool)> {
    let scale = match column_type {
        ColumnType::Decimal { scale, .. } => scale,
        ColumnType::Int32 | ColumnType::Int64 => 0,
        ColumnType::Date => {
            return match value {
                Scalar::Date(d) => Some((i64::from(*d), true)),
                _ => None,
            };
        }
        ColumnType::Timestamp | ColumnType::TimestampTz => {
            return match value {
                Scalar::Timestamp(m) | Scalar::TimestampTz(m) => Some((*m, true)),
                _ => None,
            };
        }
        _ => return None,
    };
    match value {
        Scalar::Int(_) | Scalar::Decimal(..) => {
            let (v, s) = match value {
                Scalar::Int(i) => (i128::from(*i), 0u8),
                Scalar::Decimal(v, s) => (*v, *s),
                _ => return None,
            };
            let (raw, exact) = if s <= scale {
                (
                    v.checked_mul(tidepool_expr::scalar::pow10(scale - s))?,
                    true,
                )
            } else {
                let divisor = tidepool_expr::scalar::pow10(s - scale);
                let (q, r) = (v.div_euclid(divisor), v.rem_euclid(divisor));
                (if r > 0 { q + 1 } else { q }, r == 0)
            };
            Some((i64::try_from(raw).ok()?, exact))
        }
        Scalar::Float(f) => {
            let scaled = f * 10f64.powi(i32::from(scale));
            #[allow(clippy::cast_possible_truncation)]
            let ceil = scaled.ceil() as i64;
            #[allow(clippy::cast_precision_loss)]
            let exact = (ceil as f64 - scaled).abs() < f64::EPSILON;
            scaled.is_finite().then_some((ceil, exact))
        }
        _ => None,
    }
}

/// The value of every code of a dictionary, decoded.
pub(crate) fn dict_value(layout: &ColumnLayout, dict: Option<&DictSnapshot>, code: u32) -> Scalar {
    let Some(dict) = dict else {
        return Scalar::Null;
    };
    match dict.get(code) {
        DictValue::Null => Scalar::Null,
        DictValue::Str(s) => Scalar::String(s.to_string()),
        DictValue::Int(v) => match layout.column_type {
            ColumnType::Float64 => {
                #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
                let bits = v as u64;
                Scalar::Float(f64::from_bits(bits))
            }
            ColumnType::Decimal { scale, .. } => Scalar::Decimal(v, scale),
            t => scalar(Value::from_i64(t, i64::try_from(v).unwrap_or(i64::MAX))),
        },
    }
}

/// One value per code of `read`'s final dictionary: for building tests.
fn code_space(read: &Read) -> usize {
    match &read.derived {
        Some(derived) => derived.values.len(),
        None => read.dict.map_or(1, |d| d.len() as usize + 1),
    }
}

/// Most codes `ARG_MAX`/`ARG_MIN` sort to compare by; past it, comparing
/// the values themselves (the general path) is no slower.
const RANKED: usize = 1 << 20;

/// What a read gives a computed argument, if it's a number.
fn leaf(read: &Read) -> Option<Leaf> {
    match read.kind {
        Kind::Ints => match read.layout.column_type {
            ColumnType::Int32 | ColumnType::Int64 => Some(Leaf::Stored(Type::Int)),
            ColumnType::Decimal { scale, .. } => Some(Leaf::Stored(Type::Decimal(scale))),
            _ => None,
        },
        Kind::Floats => Some(Leaf::Stored(Type::Float)),
        Kind::Codes => matches!(read.ty, Type::Int | Type::Float | Type::Decimal(_)).then(|| {
            let codes = (0..code_space(read)).map(|c| u32::try_from(c).unwrap_or(0));
            Leaf::Coded(read.ty, codes.map(|c| read.code_value(c)).collect())
        }),
        Kind::Text => None,
    }
}

/// Can this anchor plan run the fast way? Prepare it if so.
#[allow(clippy::too_many_lines, clippy::match_same_arms)]
pub(crate) fn prepare<'s>(
    model: &Model,
    snapshot: &'s Snapshot,
    plan: &AnchorPlan,
    caches: Option<&Caches>,
) -> Option<Prepared<'s>> {
    // a row counting in several groups: the general path
    if plan.dims.len() > MAX_DIMS || plan.window.is_some() {
        return None;
    }
    let mut reads = Vec::new();
    for access in &plan.accesses {
        // a column, or a derived field over one dictionary column
        let (target_column, expr) = match &access.target {
            Target::Column(column) | Target::Ancestor { column, .. } => (*column, None),
            Target::Derived(expr) => {
                let mut slots = expr.slots();
                slots.dedup();
                let [slot] = slots.as_slice() else {
                    return None;
                };
                (*slot as usize, Some((expr, *slot)))
            }
        };
        let target_table = access.path.last().map_or(plan.table, |h| h.to);
        let target = snapshot.table(target_table)?;
        let layout = target.layouts.get(target_column)?.clone();
        let kind = kind_of(&layout)?;
        // text is searched where it's stored: the anchor's own column
        if kind == Kind::Text && (!access.path.is_empty() || expr.is_some()) {
            return None;
        }
        let dict = layout.dict.and_then(|d| snapshot.dicts.get(&d));
        let derived = match (expr, &access.target) {
            (None, Target::Ancestor { depth, .. }) => {
                let (Kind::Codes, Some(base)) = (kind, dict) else {
                    return None;
                };
                let columns = crate::hierarchy::columns(model, &access.field)?;
                let tree = crate::hierarchy::get(snapshot, caches, target_table, &columns).ok()?;
                Some(tree.ancestors(*depth, base))
            }
            (None, _) => None,
            (Some((expr, slot)), _) => {
                let (Kind::Codes, Some(id), Some(base)) = (kind, layout.dict, dict) else {
                    return None;
                };
                Some(match caches {
                    Some(caches) => caches.derived(id, expr, slot, &layout, base),
                    None => Arc::new(DerivedDict::empty().extend(expr, slot, &layout, base)),
                })
            }
        };
        // a derived field's values, for keying caches built from them
        let variant = match (&access.target, expr) {
            (Target::Ancestor { depth, .. }, _) => format!("ancestor:{depth}"),
            (_, expr) => expr.map(|(e, _)| format!("{e:?}")).unwrap_or_default(),
        };
        let (column, gathered) = match access.path.first() {
            None => (target_column, None),
            Some(first) => {
                // the target's values by its key, then back along the path:
                // each table's values by its own key
                let build = || {
                    let mut values =
                        scatter(model, snapshot, target_table, target_column, kind, None)?;
                    for (i, hop) in access.path.iter().enumerate().skip(1).rev() {
                        values = scatter(
                            model,
                            snapshot,
                            access.path[i - 1].to,
                            hop.fk_column,
                            kind,
                            Some(&values),
                        )?;
                    }
                    // base codes → derived codes (a missing row's 0 too)
                    let mut missing = 0;
                    if let (Some(derived), Values::Codes(codes)) = (&derived, &mut values) {
                        let to = |code: u32| derived.map.get(code as usize).copied().unwrap_or(0);
                        for c in codes.iter_mut() {
                            *c = to(*c);
                        }
                        missing = to(0);
                    }
                    Some(Map::narrow(values, missing))
                };
                let map = match caches {
                    Some(caches) => {
                        let tables = access
                            .path
                            .iter()
                            .map(|hop| snapshot.tables.get(&hop.to))
                            .collect::<Option<Vec<_>>>()?;
                        let hops = access.path.iter().map(|h| h.fk_column).collect();
                        // one hop, and the values as stored: what a map of
                        // the table as it was says of rows that are still
                        // there needn't be read again
                        let grow = |old: &Map, seen: &Seen| {
                            if access.path.len() != 1 || derived.as_ref().is_some_and(|d| d.fixed) {
                                return None;
                            }
                            let key = key_column(model, target_table)?;
                            old.grown(seen, target, key, target_column, derived.as_deref())
                        };
                        caches.map(
                            &snapshot.model,
                            &tables,
                            hops,
                            target_column,
                            &variant,
                            grow,
                            build,
                        )?
                    }
                    None => Arc::new(build()?),
                };
                (first.fk_column, Some(map))
            }
        };
        let keys = snapshot
            .table(plan.table)
            .and_then(|t| t.layouts.get(column)?.dict)
            .and_then(|d| snapshot.dicts.get(&d))
            .map_or(1, |d| d.len() as usize + 1);
        // related codes are worth materializing per anchor row
        let joined = match (caches, &gathered) {
            (Some(caches), Some(map)) if map.is_codes() => {
                let anchor = snapshot.table(plan.table)?;
                Some(
                    anchor
                        .segments
                        .iter()
                        .map(|s| caches.join(&s.data, map))
                        .collect(),
                )
            }
            _ => None,
        };
        // a shifted time column read as itself: stored integers are moved
        // as they load; anything computed from it takes the general path
        if access.shift.is_some()
            && !(kind == Kind::Ints
                && matches!(access.target, Target::Column(_))
                && matches!(access.ty, Type::Date | Type::Timestamp | Type::TimestampTz))
        {
            return None;
        }
        reads.push(Read {
            column,
            kind,
            ty: access.ty,
            derived,
            gathered,
            joined,
            layout,
            dict,
            shift: access.shift.map(|s| s.by),
            keys,
        });
    }

    let mut conditions = plan
        .conditions
        .iter()
        .map(|(access, condition)| {
            let read = &reads[*access];
            let test = match read.kind {
                Kind::Text => {
                    let Condition::Contains(needle) = condition else {
                        return None;
                    };
                    let hits = caches.and_then(|caches| {
                        let anchor = snapshot.table(plan.table)?;
                        Some(
                            anchor
                                .segments
                                .iter()
                                .map(|s| caches.text(&s.data, read.column, needle))
                                .collect(),
                        )
                    });
                    Test::Text {
                        needle: Arc::clone(needle),
                        hits,
                    }
                }
                Kind::Codes => Test::Codes(
                    (0..code_space(read))
                        .map(|c| condition.matches(&read.code_value(u32::try_from(c).unwrap_or(0))))
                        .collect(),
                ),
                Kind::Ints => match condition {
                    Condition::In(values) => Test::IntIn(
                        values
                            .iter()
                            .map(|v| raw_ceil(v, read.layout.column_type))
                            .collect::<Option<Vec<_>>>()?
                            .into_iter()
                            .filter(|(_, exact)| *exact)
                            .map(|(raw, _)| raw)
                            .collect(),
                    ),
                    Condition::Set(set) => Test::IntIn(
                        set.values()
                            .iter()
                            .map(|v| raw_ceil(v, read.layout.column_type))
                            .collect::<Option<Vec<_>>>()?
                            .into_iter()
                            .filter(|(_, exact)| *exact)
                            .map(|(raw, _)| raw)
                            .collect(),
                    ),
                    Condition::Contains(_) => return None,
                    Condition::Range { from, to } => {
                        let bound = |b: &Option<Scalar>| match b {
                            None => Some(None),
                            Some(v) => {
                                raw_ceil(v, read.layout.column_type).map(|(raw, _)| Some(raw))
                            }
                        };
                        Test::IntRange(bound(from)?, bound(to)?)
                    }
                },
                Kind::Floats => Test::Floats(condition.clone()),
            };
            let own = read.gathered.is_none() && read.derived.is_none() && read.shift.is_none();
            let bounds = match &test {
                Test::IntRange(..) | Test::IntIn(_) if own => Bounds::Ints(caches.and_then(|c| {
                    let anchor = snapshot.table(plan.table)?;
                    Some(c.zones(&anchor.segments, read.column))
                })),
                Test::Codes(pass) if own => Bounds::Codes(
                    pass.iter()
                        .enumerate()
                        .filter(|(_, pass)| **pass)
                        .filter_map(|(code, _)| u32::try_from(code).ok())
                        .collect(),
                ),
                _ => Bounds::None,
            };
            Some((*access, test, bounds))
        })
        .collect::<Option<Vec<_>>>()?;
    // searches last: they cost the most per row, so the cheaper tests
    // leave them fewer rows
    conditions.sort_by_key(|(_, test, _)| matches!(test, Test::Text { .. }));

    let mut aggs = Vec::new();
    for agg in &plan.aggs {
        // every aggregate sees every condition (the planner splits anchors
        // by selection set, so this is the norm)
        if agg.conditions.len() != plan.conditions.len() {
            return None;
        }
        let call = &agg.call;
        let (arg, computed) = match &call.arg {
            None => (None, None),
            Some(Expr::Column { slot, .. }) => (Some(*slot as usize), None),
            Some(expr) => (None, Some(Compute::new(expr, &|read| leaf(&reads[read]))?)),
        };
        let by = match &call.by {
            None => None,
            Some(Expr::Column { slot, .. }) => Some(*slot as usize),
            Some(_) => return None,
        };
        // what each function can do the fast way
        let arg_kind = arg.map(|a| reads[a].kind);
        if arg_kind == Some(Kind::Text) {
            return None;
        }
        let ok = match (call.func, call.distinct, arg_kind) {
            _ if computed.is_some() => computed.as_ref().is_some_and(|c| {
                !call.distinct
                    && match call.func {
                        AggFunc::Count | AggFunc::Avg => true,
                        AggFunc::Sum => call.ty == c.ty,
                        _ => false,
                    }
            }),
            (AggFunc::ArgMax | AggFunc::ArgMin, false, Some(_)) => {
                [arg, by].into_iter().all(|read| {
                    read.map(|r| &reads[r]).is_some_and(|r| match r.kind {
                        Kind::Text => false,
                        // compared by rank, which takes sorting the dictionary
                        Kind::Codes => code_space(r) <= RANKED,
                        Kind::Ints | Kind::Floats => true,
                    })
                })
            }
            (AggFunc::CountStar, _, _) => true,
            (AggFunc::Count, _, Some(_)) => true,
            (AggFunc::Sum, false, Some(Kind::Ints)) => {
                let scale = match reads[arg.unwrap_or(0)].layout.column_type {
                    ColumnType::Decimal { scale, .. } => Some(scale),
                    ColumnType::Int32 | ColumnType::Int64 => None,
                    _ => return None,
                };
                match (call.ty, scale) {
                    (Type::Decimal(s), Some(scale)) => s == scale,
                    (Type::Int, None) => true,
                    _ => false,
                }
            }
            (AggFunc::Sum, false, Some(Kind::Floats)) => call.ty == Type::Float,
            (AggFunc::Avg, false, Some(Kind::Ints | Kind::Floats)) => true,
            (AggFunc::Min | AggFunc::Max, _, Some(_)) => true,
            // over plain numbers (a decimal is its scaled integer)
            (
                AggFunc::Median
                | AggFunc::Percentile
                | AggFunc::StddevSamp
                | AggFunc::StddevPop
                | AggFunc::VarSamp
                | AggFunc::VarPop,
                false,
                Some(Kind::Ints | Kind::Floats),
            ) => matches!(
                reads[arg.unwrap_or(0)].layout.column_type,
                ColumnType::Int32
                    | ColumnType::Int64
                    | ColumnType::Float64
                    | ColumnType::Decimal { .. }
            ),
            _ => false,
        };
        if !ok {
            return None;
        }
        let filter = match &call.filter {
            None => None,
            Some(filter) => {
                let slots = filter.slots();
                let [slot] = slots.as_slice() else {
                    return None;
                };
                let read = &reads[*slot as usize];
                if read.kind != Kind::Codes {
                    return None;
                }
                let table = (0..code_space(read))
                    .map(|c| {
                        let value = read.code_value(u32::try_from(c).unwrap_or(0));
                        eval(filter, &OneSlot { slot: *slot, value }) == Scalar::Bool(true)
                    })
                    .collect();
                Some((*slot as usize, table))
            }
        };
        aggs.push(Agg {
            func: call.func,
            distinct: call.distinct,
            arg,
            computed,
            by,
            filter,
            ty: call.ty,
            fraction: call.fraction,
        });
    }

    let dims: Vec<(usize, Option<Part>)> = plan.dims.clone();
    for (access, part) in &dims {
        let read = &reads[*access];
        let temporal = matches!(read.ty, Type::Date | Type::Timestamp | Type::TimestampTz);
        if part.is_some() && !temporal {
            return None;
        }
        if read.kind == Kind::Floats && part.is_some() || read.kind == Kind::Text {
            return None;
        }
    }
    let dense = dims
        .iter()
        .map(|(access, part)| {
            (reads[*access].kind == Kind::Codes && part.is_none())
                .then(|| code_space(&reads[*access]))
        })
        .collect::<Option<Vec<usize>>>()
        .filter(|spaces| {
            spaces
                .iter()
                .try_fold(1usize, |acc, s| acc.checked_mul(*s))
                .is_some_and(|n| n <= DENSE_LIMIT)
        });

    Some(Prepared {
        reads,
        dims,
        conditions,
        aggs,
        dense,
    })
}

/// A row with one slot set, for evaluating a filter per dictionary value.
struct OneSlot {
    slot: u32,
    value: Scalar,
}

impl Row for OneSlot {
    fn get(&self, slot: u32) -> Scalar {
        if slot == self.slot {
            self.value.clone()
        } else {
            Scalar::Null
        }
    }
}

/// Decode `rows` of a column into `out` (of the column's kind), reusing
/// its buffers.
fn decode_into(column: &ColumnData, rows: Range<usize>, out: &mut Values) {
    match out {
        Values::Codes(v) => column.decode_codes(rows, v),
        Values::Ints(v, n) => column.decode_i64(rows, v, n),
        Values::Floats(v, n) => column.decode_f64(rows, v, n),
    }
}

/// Move stored dates (days) or timestamps (microseconds) by `shift`: every
/// value, or those at `sel`. Rows of one morsel are mostly a few days, so
/// the last day's answer is kept. A value past the calendar's range (and a
/// NULL's placeholder) stays as it is.
fn move_in_time(shift: Shift, ty: Type, values: &mut [i64], sel: Option<&[u32]>) {
    let mut last: Option<(i64, i64)> = None;
    let mut day = |d: i64| -> i64 {
        match last {
            Some((from, to)) if from == d => to,
            _ => {
                let to = shift.days(d).unwrap_or(d);
                last = Some((d, to));
                to
            }
        }
    };
    let mut one = |v: &mut i64| {
        *v = if ty == Type::Date {
            day(*v)
        } else {
            let (d, time) = (v.div_euclid(DAY), v.rem_euclid(DAY));
            day(d).saturating_mul(DAY).saturating_add(time)
        };
    };
    match sel {
        Some(sel) => {
            for r in sel {
                if let Some(v) = values.get_mut(*r as usize) {
                    one(v);
                }
            }
        }
        None => values.iter_mut().for_each(one),
    }
}

/// Decode `rows` of a column as `kind`.
fn decode(column: &ColumnData, kind: Kind, rows: Range<usize>) -> Values {
    let mut out = Values::empty(kind);
    decode_into(column, rows, &mut out);
    out
}

/// Values by a referenced key, for following a relationship. Codes are
/// stored as narrow as they fit: these maps are read at random, so the
/// smaller they are, the more of them stays in cache.
pub(crate) struct Map {
    data: MapData,
    /// The code of a key with no row: past the end of the map (a cached map
    /// predates keys added since), or a key whose row doesn't exist. Code 0
    /// (NULL), except for a derived field that is non-NULL over NULLs.
    missing: u32,
}

/// The rows of a table a map was built from: enough to tell which have come
/// and gone since (row ids never change).
pub(crate) struct Seen {
    high: u64,
    /// Each segment's delete bitmap, by its first row id.
    deletes: Vec<Was>,
}

/// What changed in a table since it was [`Seen`]: by segment, the rows
/// deleted, and the first row that is new.
struct Changes {
    deleted: Vec<(usize, Vec<u32>)>,
    added: Vec<(usize, usize)>,
}

impl Seen {
    pub(crate) fn new(table: &TableSnapshot) -> Self {
        Self {
            high: end(table),
            deletes: table
                .segments
                .iter()
                .map(|v| (v.data.start, v.data.rows, Arc::clone(&v.deletes)))
                .collect(),
        }
    }

    /// `None` when rows that were there are gone without a trace, or more
    /// than a quarter of the table changed.
    fn changes(&self, now: &TableSnapshot) -> Option<Changes> {
        let mut changes = Changes {
            deleted: Vec::new(),
            added: Vec::new(),
        };
        let mut work = 0u64;
        for (s, view) in now.segments.iter().enumerate() {
            let (start, rows) = (view.data.start, u64::from(view.data.rows));
            let from = self.high.saturating_sub(start).min(rows);
            if from < rows {
                work += rows - from;
                changes.added.push((s, usize::try_from(from).ok()?));
            }
            if from == 0 || view.deletes.is_empty() {
                continue;
            }
            // the bitmaps its rows had, one or (sealed since) several
            let mut gone = (*view.deletes).clone();
            gone.remove_range(u32::try_from(from).unwrap_or(u32::MAX)..);
            let first = self
                .deletes
                .partition_point(|(at, n, _)| at + u64::from(*n) <= start);
            for (at, _, before) in &self.deletes[first..] {
                if *at >= start + rows {
                    break;
                }
                if *at == start {
                    gone -= &**before;
                } else {
                    for row in before.iter() {
                        let id = at + u64::from(row);
                        if let Ok(row) = u32::try_from(id.saturating_sub(start)) {
                            gone.remove(row);
                        }
                    }
                }
            }
            if !gone.is_empty() {
                work += gone.len();
                changes.deleted.push((s, gone.into_iter().collect()));
            }
        }
        let was: u64 = self.deletes.iter().map(|(_, n, _)| u64::from(*n)).sum();
        (self.high <= end(now) && all_accounted(&self.deletes, now) && work <= was / 4 + 16)
            .then_some(changes)
    }
}

/// A segment as it was: its first row id, its rows, and its deletes.
type Was = (u64, u32, Arc<RoaringBitmap>);

/// Whether every one of `was` is still in `now`, perhaps within a larger
/// segment, or held only rows already known to be deleted: the store lets
/// go of segments with no rows left.
fn all_accounted(was: &[Was], now: &TableSnapshot) -> bool {
    was.iter().all(|(start, rows, deletes)| {
        let at = now
            .segments
            .partition_point(|s| s.data.start + u64::from(s.data.rows) <= *start);
        now.segments.get(at).is_some_and(|s| s.data.start <= *start)
            || deletes.len() == u64::from(*rows)
    })
}

/// Whether `view` is just as it was in `was` (in row id order).
fn unchanged(was: &[Was], view: &SegmentView) -> bool {
    let at = was.partition_point(|(start, ..)| *start < view.data.start);
    was.get(at).is_some_and(|(start, rows, deletes)| {
        *start == view.data.start && *rows == view.data.rows && Arc::ptr_eq(deletes, &view.deletes)
    })
}

/// The row id after a table's last.
fn end(table: &TableSnapshot) -> u64 {
    table
        .segments
        .iter()
        .map(|v| v.data.start + u64::from(v.data.rows))
        .max()
        .unwrap_or(0)
}

enum MapData {
    Codes8(Vec<u8>),
    Codes16(Vec<u16>),
    Values(Values),
}

impl Map {
    /// The code for key `code` (a code map's).
    fn code(&self, code: usize) -> u32 {
        match &self.data {
            MapData::Codes8(m) => m.get(code).map_or(self.missing, |c| u32::from(*c)),
            MapData::Codes16(m) => m.get(code).map_or(self.missing, |c| u32::from(*c)),
            MapData::Values(Values::Codes(m)) => m.get(code).copied().unwrap_or(self.missing),
            MapData::Values(_) => 0,
        }
    }

    fn is_codes(&self) -> bool {
        matches!(
            self.data,
            MapData::Codes8(_) | MapData::Codes16(_) | MapData::Values(Values::Codes(_))
        )
    }

    /// One morsel of a join column: `rows` of the foreign key, followed.
    fn narrow_rows(&self, column: &ColumnData, rows: Range<usize>) -> Narrow {
        match &self.data {
            MapData::Codes8(m) => {
                let mut out = Vec::new();
                // `missing` is one of the map's codes, so it fits too
                column.map_codes(rows, m, u8::try_from(self.missing).unwrap_or(0), &mut out);
                Narrow::U8(out.into())
            }
            MapData::Codes16(m) => {
                let mut out = Vec::new();
                column.map_codes(rows, m, u16::try_from(self.missing).unwrap_or(0), &mut out);
                Narrow::U16(out.into())
            }
            MapData::Values(Values::Codes(m)) => {
                let mut out = Vec::new();
                column.map_codes(rows, m, self.missing, &mut out);
                Narrow::U32(out.into())
            }
            MapData::Values(_) => Narrow::U32(Box::new([])),
        }
    }

    /// Whether this map and `old` give the same value for the first `keys`
    /// codes.
    fn agrees(&self, old: &Self, keys: usize) -> bool {
        fn same<T: Copy + PartialEq>(a: &[T], b: &[T], keys: usize, missing: (T, T)) -> bool {
            let both = keys.min(a.len()).min(b.len());
            // past the end of one, or of both
            a[..both] == b[..both]
                && (both..keys.min(a.len().max(b.len()))).all(|c| {
                    a.get(c).copied().unwrap_or(missing.0) == b.get(c).copied().unwrap_or(missing.1)
                })
        }
        if std::ptr::eq(self, old) {
            return true;
        }
        if self.missing != old.missing {
            return false;
        }
        match (&self.data, &old.data) {
            (MapData::Codes8(a), MapData::Codes8(b)) => {
                let missing = u8::try_from(self.missing).unwrap_or(0);
                same(a, b, keys, (missing, missing))
            }
            (MapData::Codes16(a), MapData::Codes16(b)) => {
                let missing = u16::try_from(self.missing).unwrap_or(0);
                same(a, b, keys, (missing, missing))
            }
            (MapData::Values(Values::Ints(a, n)), MapData::Values(Values::Ints(b, m))) => {
                // a NULL's placeholder is always 0
                same(a, b, keys, (0, 0)) && same(n, m, keys, (true, true))
            }
            (MapData::Values(Values::Floats(a, n)), MapData::Values(Values::Floats(b, m))) => {
                same(a, b, keys, (0.0, 0.0)) && same(n, m, keys, (true, true))
            }
            // codes, perhaps wider than they were
            _ => {
                self.is_codes()
                    && old.is_codes()
                    && (0..keys.min(self.len().max(old.len()))).all(|c| self.code(c) == old.code(c))
            }
        }
    }

    fn len(&self) -> usize {
        match &self.data {
            MapData::Codes8(m) => m.len(),
            MapData::Codes16(m) => m.len(),
            MapData::Values(Values::Codes(m)) => m.len(),
            MapData::Values(Values::Ints(m, _)) => m.len(),
            MapData::Values(Values::Floats(m, _)) => m.len(),
        }
    }

    /// This map, of `column` by `key` over the rows of `seen`, brought up to
    /// date with `now`: only the rows deleted and appended since are read.
    /// `None` when that isn't all that changed, or it isn't worth it.
    fn grown(
        &self,
        seen: &Seen,
        now: &TableSnapshot,
        key: usize,
        column: usize,
        derived: Option<&DerivedDict>,
    ) -> Option<Self> {
        let changes = seen.changes(now)?;
        let to = |code: u32| match derived {
            Some(d) => d.map.get(code as usize).copied().unwrap_or(0),
            None => code,
        };
        // a missing row's code can't have changed, or every key would have
        if self.is_codes() && self.missing != to(0) {
            return None;
        }
        let mut values = match &self.data {
            MapData::Codes8(m) => Values::Codes(m.iter().map(|c| u32::from(*c)).collect()),
            MapData::Codes16(m) => Values::Codes(m.iter().map(|c| u32::from(*c)).collect()),
            MapData::Values(Values::Codes(m)) => Values::Codes(m.clone()),
            MapData::Values(Values::Ints(v, n)) => Values::Ints(v.clone(), n.clone()),
            MapData::Values(Values::Floats(v, n)) => Values::Floats(v.clone(), n.clone()),
        };
        let kind = match &values {
            Values::Codes(_) => Kind::Codes,
            Values::Ints(..) => Kind::Ints,
            Values::Floats(..) => Kind::Floats,
        };
        let code_of = |view: &SegmentView, row: usize| match view.data.columns[key].get(row) {
            tidepool_store::column::Raw::Code(code) => Some(code as usize),
            _ => None,
        };
        // first the rows that went, then the ones that came: an upsert is
        // both, for one key
        for (segment, rows) in &changes.deleted {
            let view = &now.segments[*segment];
            for row in rows {
                let code = code_of(view, *row as usize)?;
                match &mut values {
                    Values::Codes(v) => *v.get_mut(code)? = self.missing,
                    Values::Ints(v, n) => {
                        *v.get_mut(code)? = 0;
                        *n.get_mut(code)? = true;
                    }
                    Values::Floats(v, n) => {
                        *v.get_mut(code)? = 0.0;
                        *n.get_mut(code)? = true;
                    }
                }
            }
        }
        for (segment, from) in &changes.added {
            let view = &now.segments[*segment];
            let rows = *from..view.data.rows as usize;
            let read = decode(&view.data.columns[column], kind, rows.clone());
            for (i, row) in rows.enumerate() {
                if view.deletes.contains(u32::try_from(row).ok()?) {
                    continue;
                }
                let code = code_of(view, row)?;
                match &mut values {
                    Values::Codes(v) if v.len() <= code => v.resize(code + 1, self.missing),
                    Values::Ints(v, n) if v.len() <= code => {
                        v.resize(code + 1, 0);
                        n.resize(code + 1, true);
                    }
                    Values::Floats(v, n) if v.len() <= code => {
                        v.resize(code + 1, 0.0);
                        n.resize(code + 1, true);
                    }
                    _ => {}
                }
                match (&mut values, &read) {
                    (Values::Codes(v), Values::Codes(c)) => v[code] = to(c[i]),
                    (values, read) => values.set(code, read, i),
                }
            }
        }
        Some(Self::narrow(values, self.missing))
    }

    /// `values` by key, `missing` for keys past the end.
    fn narrow(values: Values, missing: u32) -> Self {
        let data = match values {
            Values::Codes(codes) => {
                let max = codes.iter().max().copied().unwrap_or(0).max(missing);
                if u8::try_from(max).is_ok() {
                    MapData::Codes8(
                        codes
                            .iter()
                            .map(|c| u8::try_from(*c).unwrap_or(0))
                            .collect(),
                    )
                } else if u16::try_from(max).is_ok() {
                    MapData::Codes16(
                        codes
                            .iter()
                            .map(|c| u16::try_from(*c).unwrap_or(0))
                            .collect(),
                    )
                } else {
                    MapData::Values(Values::Codes(codes))
                }
            }
            other => MapData::Values(other),
        };
        Self { data, missing }
    }
}

/// Decode `rows` of a foreign-key column through `map` into `out`:
/// following the relationship.
fn follow_into(column: &ColumnData, map: &Map, rows: Range<usize>, out: &mut Values) {
    match (&map.data, out) {
        (MapData::Codes8(m), Values::Codes(v)) => column.map_codes(rows, m, map.missing, v),
        (MapData::Codes16(m), Values::Codes(v)) => column.map_codes(rows, m, map.missing, v),
        (MapData::Values(Values::Codes(m)), Values::Codes(v)) => {
            column.map_codes(rows, m, map.missing, v);
        }
        (MapData::Values(values), out) => through_into(column, values, rows, out),
        _ => {}
    }
}

/// Decode `rows` of a foreign-key column through `map` (values by the
/// referenced key) into `out`.
fn through_into(column: &ColumnData, map: &Values, rows: Range<usize>, out: &mut Values) {
    match (map, out) {
        (Values::Codes(m), Values::Codes(v)) => column.map_codes(rows, m, 0, v),
        (Values::Ints(m, nulls), Values::Ints(v, n)) => {
            column.map_codes(rows.clone(), m, 0, v);
            column.map_codes(rows, nulls, true, n);
        }
        (Values::Floats(m, nulls), Values::Floats(v, n)) => {
            column.map_codes(rows.clone(), m, 0.0, v);
            column.map_codes(rows, nulls, true, n);
        }
        _ => {}
    }
}

/// The primary-key column of `table`, by position.
fn key_column(model: &Model, table: TableId) -> Option<usize> {
    let spec = model.table(table)?;
    spec.primary_key
        .first()
        .and_then(|id| spec.columns.iter().position(|c| c.id == *id))
}

/// `column` of `table`'s live rows (followed through `inner` when it is a
/// foreign key), indexed by the row's primary-key code. Missing keys are
/// NULL.
fn scatter(
    model: &Model,
    snapshot: &Snapshot,
    table: TableId,
    column: usize,
    kind: Kind,
    inner: Option<&Values>,
) -> Option<Values> {
    let stored = snapshot.table(table)?;
    let key = key_column(model, table)?;
    let keys = stored
        .layouts
        .get(key)?
        .dict
        .and_then(|d| snapshot.dicts.get(&d))?
        .len() as usize
        + 1;
    let mut out = match kind {
        Kind::Codes => Values::Codes(vec![0; keys]),
        Kind::Ints => Values::Ints(vec![0; keys], vec![true; keys]),
        Kind::Floats => Values::Floats(vec![0.0; keys], vec![true; keys]),
        Kind::Text => return None,
    };
    let mut codes = Vec::new();
    for segment in stored.segments.iter() {
        let rows = 0..segment.data.rows as usize;
        segment.data.columns[key].decode_codes(rows.clone(), &mut codes);
        let values = match inner {
            None => decode(&segment.data.columns[column], kind, rows),
            Some(map) => {
                let mut out = Values::empty(kind);
                through_into(&segment.data.columns[column], map, rows, &mut out);
                out
            }
        };
        let deleted: Vec<u32> = segment.deletes.iter().collect();
        let mut deleted = deleted.into_iter().peekable();
        for (row, code) in codes.iter().enumerate() {
            if deleted.peek().is_some_and(|d| *d as usize == row) {
                deleted.next();
                continue;
            }
            out.set(*code as usize, &values, row);
        }
    }
    Some(out)
}

/// Keep the rows of `sel` that pass `keep`, in order. Branch-free: about
/// half the rows pass a typical selection, which is the worst case for a
/// predicted branch.
fn compact(sel: &mut Vec<u32>, keep: impl Fn(u32) -> bool) {
    let mut kept = 0;
    for i in 0..sel.len() {
        let r = sel[i];
        sel[kept] = r;
        kept += usize::from(keep(r));
    }
    sel.truncate(kept);
}

/// Decode only the rows in `sel` when fewer than one in this many are left.
const SPARSE: usize = 4;

/// A join column's chunk as codes in `out`: every row, or `sel`'s.
fn widen(chunk: &Narrow, sel: Option<&[u32]>, out: &mut Vec<u32>) {
    fn copy<T: Copy + Into<u32>>(codes: &[T], sel: Option<&[u32]>, out: &mut Vec<u32>) {
        match sel {
            None => {
                out.clear();
                out.extend(codes.iter().map(|c| (*c).into()));
            }
            Some(sel) => {
                out.resize(codes.len(), 0);
                for r in sel {
                    out[*r as usize] = codes[*r as usize].into();
                }
            }
        }
    }
    match chunk {
        Narrow::U8(c) => copy(c, sel, out),
        Narrow::U16(c) => copy(c, sel, out),
        Narrow::U32(c) => copy(c, sel, out),
    }
}

/// [`Prepared::load`] for a few rows: `sel`'s, relative to `rows.start`.
/// Other rows of `out` keep whatever they held.
fn sparse_into(
    column: &ColumnData,
    read: &Read,
    rows: Range<usize>,
    sel: &[u32],
    out: &mut Values,
) {
    let (start, len) = (rows.start, rows.len());
    match (read.gathered.as_deref(), out) {
        (None, Values::Codes(o)) => column.gather_codes(start, sel, len, o),
        (None, Values::Ints(v, n)) => column.gather_i64(start, sel, len, v, n),
        (None, Values::Floats(v, n)) => column.gather_f64(start, sel, len, v, n),
        (Some(map), Values::Codes(o)) => {
            o.resize(len, 0);
            match &map.data {
                MapData::Codes8(m) => column.gather_map_codes(start, sel, m, map.missing, o),
                MapData::Codes16(m) => column.gather_map_codes(start, sel, m, map.missing, o),
                MapData::Values(Values::Codes(m)) => {
                    column.gather_map_codes(start, sel, m, map.missing, o);
                }
                MapData::Values(_) => {}
            }
        }
        (Some(map), Values::Ints(v, n)) => {
            let MapData::Values(Values::Ints(m, nulls)) = &map.data else {
                return;
            };
            v.resize(len, 0);
            n.resize(len, true);
            column.gather_map_codes(start, sel, m, 0, v);
            column.gather_map_codes(start, sel, nulls, true, n);
        }
        (Some(map), Values::Floats(v, n)) => {
            let MapData::Values(Values::Floats(m, nulls)) = &map.data else {
                return;
            };
            v.resize(len, 0.0);
            n.resize(len, true);
            column.gather_map_codes(start, sel, m, 0.0, v);
            column.gather_map_codes(start, sel, nulls, true, n);
        }
    }
}

/// One value, for the less common paths (non-dense group keys, MIN/MAX).
#[derive(Clone, Copy, Debug, PartialEq)]
enum Cell {
    Null,
    Code(u32),
    Int(i64),
    Float(f64),
}

/// One read's values for the rows of a morsel.
pub(crate) enum Values {
    /// 0 is NULL.
    Codes(Vec<u32>),
    Ints(Vec<i64>, Vec<bool>),
    Floats(Vec<f64>, Vec<bool>),
}

impl Values {
    fn empty(kind: Kind) -> Self {
        match kind {
            // text is never decoded
            Kind::Codes | Kind::Text => Self::Codes(Vec::new()),
            Kind::Ints => Self::Ints(Vec::new(), Vec::new()),
            Kind::Floats => Self::Floats(Vec::new(), Vec::new()),
        }
    }

    fn cell(&self, row: usize) -> Cell {
        match self {
            Self::Codes(c) => match c[row] {
                0 => Cell::Null,
                code => Cell::Code(code),
            },
            Self::Ints(v, n) => {
                if n[row] {
                    Cell::Null
                } else {
                    Cell::Int(v[row])
                }
            }
            Self::Floats(v, n) => {
                if n[row] {
                    Cell::Null
                } else {
                    Cell::Float(v[row])
                }
            }
        }
    }

    /// `self[at] = from[row]`.
    fn set(&mut self, at: usize, from: &Self, row: usize) {
        match (self, from) {
            (Self::Codes(to), Self::Codes(c)) => to[at] = c[row],
            (Self::Ints(to, to_nulls), Self::Ints(v, n)) => {
                to[at] = v[row];
                to_nulls[at] = n[row];
            }
            (Self::Floats(to, to_nulls), Self::Floats(v, n)) => {
                to[at] = v[row];
                to_nulls[at] = n[row];
            }
            _ => {}
        }
    }

    fn is_null(&self, row: usize) -> bool {
        match self {
            Self::Codes(c) => c[row] == 0,
            Self::Ints(_, n) | Self::Floats(_, n) => n[row],
        }
    }
}

/// Room to grow: a kept result is rebuilt when a dictionary outgrows it.
fn padded(space: usize) -> usize {
    space + space / 4 + 8
}

/// An anchor's answer as of some epoch, and what it was built from: kept
/// by the engine to bring the answer up to date with only the rows that
/// changed (plan §6.5). Row ids never change, so "what was counted" is a
/// high-water mark plus the rows that were already deleted.
pub(crate) struct Incremental {
    epoch: u64,
    /// Every row below this row id was counted (or skipped as deleted).
    high: u64,
    /// Row ids below `high` not (or no longer) counted: deleted.
    deleted: RoaringTreemap,
    /// Each segment's delete bitmap as last seen, by (first row id, rows).
    segments: Vec<Was>,
    dense: Option<Vec<usize>>,
    partial: Partial,
    shared: Vec<Option<Bitset>>,
    inputs: Inputs,
}

impl Incremental {
    pub(crate) fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Bytes held, roughly: for the engine's budget.
    pub(crate) fn bytes(&self) -> usize {
        let bits: usize = self.shared.iter().flatten().map(Bitset::bytes).sum();
        let deletes = self.deleted.serialized_size();
        let segments = self.segments.len() * size_of::<Was>();
        let keys = self.partial.keys.len() * size_of::<Key>()
            + self.partial.lookup.capacity() * size_of::<(Key, u32)>();
        let states: usize = self.partial.states.iter().map(State::bytes).sum();
        bits + deletes + segments + keys + self.partial.rows.len() * 8 + states
    }

    /// The relationship maps it was built with.
    pub(crate) fn maps(&self) -> impl Iterator<Item = &Arc<Map>> {
        self.inputs.maps.iter().flatten()
    }
}

/// Which rows of a morsel a scan counts.
pub(crate) enum Task {
    /// Live rows from this offset in the segment on: everything (0), or
    /// what was appended since a result was last brought up to date.
    Add { from: usize },
    /// These rows (segment offsets, sorted), deleted since they were
    /// counted: taken back out.
    Remove(Vec<u32>),
}

/// Rows scanned per task. Tiny in debug builds, so tests over small data
/// still split segments.
pub(crate) const MORSEL: usize = if cfg!(debug_assertions) { 13 } else { 1 << 14 };

/// A group key: one part per dimension, and which parts are NULL.
type Key = ([i64; MAX_DIMS], u8);

/// A float as a group-key part; -0.0 and 0.0 group together.
fn float_part(f: f64) -> i64 {
    i64::from_ne_bytes(if f == 0.0 { 0.0f64 } else { f }.to_ne_bytes())
}

/// One aggregate's running values, one entry per group.
#[derive(Clone, Debug)]
enum State {
    Count(Vec<i64>),
    /// Sums and how many non-NULL values each holds (subtracting can
    /// bring that back to 0, when the sum is NULL again).
    SumInt(Vec<i128>, Vec<i64>),
    SumFloat(Vec<f64>, Vec<i64>),
    AvgInt(Vec<i128>, Vec<i64>),
    AvgFloat(Vec<f64>, Vec<i64>),
    Min(Vec<Option<Cell>>),
    Max(Vec<Option<Cell>>),
    DistinctCodes(Vec<RoaringBitmap>),
    DistinctNumbers(Vec<HashSet<i64>>),
    /// `MEDIAN` and `PERCENTILE_CONT`: raw values (scaled integers for
    /// decimals), counted.
    Quantile(Vec<crate::stats::Counted>),
    /// Standard deviations and variances, of raw values.
    Moments(Vec<crate::stats::Moments>),
    /// `ARG_MAX` (`true`) and `ARG_MIN`: the best row's (by, value).
    Arg(bool, Vec<Option<(Cell, Cell)>>),
}

/// Value ranks by code, for one aggregate's dictionary-coded reads.
#[derive(Default)]
struct Ranks {
    arg: Option<Vec<u32>>,
    /// Those of what `ARG_MAX`/`ARG_MIN` choose by.
    by: Option<Vec<u32>>,
}

impl State {
    fn new(agg: &Agg, reads: &[Read]) -> Self {
        let kind = match &agg.computed {
            Some(c) if c.ty == Type::Float => Some(Kind::Floats),
            Some(_) => Some(Kind::Ints),
            None => agg.arg.map(|a| reads[a].kind),
        };
        match (agg.func, agg.distinct, kind) {
            (AggFunc::Count, true, Some(Kind::Codes)) => Self::DistinctCodes(Vec::new()),
            (AggFunc::Count, true, _) => Self::DistinctNumbers(Vec::new()),
            (AggFunc::Count | AggFunc::CountStar, ..) => Self::Count(Vec::new()),
            (AggFunc::Sum, _, Some(Kind::Floats)) => Self::SumFloat(Vec::new(), Vec::new()),
            (AggFunc::Sum, ..) => Self::SumInt(Vec::new(), Vec::new()),
            (AggFunc::Avg, _, Some(Kind::Floats)) => Self::AvgFloat(Vec::new(), Vec::new()),
            (AggFunc::Avg, ..) => Self::AvgInt(Vec::new(), Vec::new()),
            (AggFunc::Min, ..) => Self::Min(Vec::new()),
            (AggFunc::Max, ..) => Self::Max(Vec::new()),
            (AggFunc::Median | AggFunc::Percentile, ..) => Self::Quantile(Vec::new()),
            (AggFunc::ArgMax, ..) => Self::Arg(true, Vec::new()),
            (AggFunc::ArgMin, ..) => Self::Arg(false, Vec::new()),
            (AggFunc::StddevSamp | AggFunc::StddevPop | AggFunc::VarSamp | AggFunc::VarPop, ..) => {
                Self::Moments(Vec::new())
            }
        }
    }

    /// Bytes held, roughly.
    fn bytes(&self) -> usize {
        match self {
            Self::Count(v) => size_of_val(&v[..]),
            Self::SumInt(v, n) | Self::AvgInt(v, n) => size_of_val(&v[..]) + size_of_val(&n[..]),
            Self::SumFloat(v, n) | Self::AvgFloat(v, n) => {
                size_of_val(&v[..]) + size_of_val(&n[..])
            }
            Self::Min(v) | Self::Max(v) => size_of_val(&v[..]),
            Self::DistinctCodes(sets) => {
                let held: usize = sets.iter().map(RoaringBitmap::serialized_size).sum();
                held + size_of_val(&sets[..])
            }
            Self::DistinctNumbers(sets) => {
                let held: usize = sets.iter().map(HashSet::capacity).sum();
                held * size_of::<i64>() + size_of_val(&sets[..])
            }
            Self::Quantile(v) => {
                let held: usize = v.iter().map(crate::stats::Counted::bytes).sum();
                held + size_of_val(&v[..])
            }
            Self::Moments(v) => size_of_val(&v[..]),
            Self::Arg(_, v) => size_of_val(&v[..]),
        }
    }

    fn grow(&mut self, groups: usize) {
        match self {
            Self::Count(v) => v.resize(groups, 0),
            Self::SumInt(s, a) => {
                s.resize(groups, 0);
                a.resize(groups, 0);
            }
            Self::SumFloat(s, a) => {
                s.resize(groups, 0.0);
                a.resize(groups, 0);
            }
            Self::AvgInt(s, c) => {
                s.resize(groups, 0);
                c.resize(groups, 0);
            }
            Self::AvgFloat(s, c) => {
                s.resize(groups, 0.0);
                c.resize(groups, 0);
            }
            Self::Min(v) | Self::Max(v) => v.resize(groups, None),
            Self::DistinctCodes(v) => v.resize_with(groups, RoaringBitmap::new),
            Self::DistinctNumbers(v) => v.resize_with(groups, HashSet::new),
            Self::Quantile(v) => v.resize_with(groups, crate::stats::Counted::default),
            Self::Moments(v) => v.resize_with(groups, crate::stats::Moments::default),
            Self::Arg(_, v) => v.resize(groups, None),
        }
    }

    /// Feed the rows `sel` (in groups `groups`) of `values`, counted
    /// `weight` times: 1 to add rows, -1 to take deleted ones back out (only
    /// for subtractable aggregates, see [`Agg::subtractable`]).
    #[allow(clippy::too_many_lines)] // one arm per state, as the others
    fn update(
        &mut self,
        sel: &[u32],
        groups: &[u32],
        values: Option<&Values>,
        by: Option<&Values>,
        ranks: &Ranks,
        weight: i64,
    ) {
        let rows = sel
            .iter()
            .map(|r| *r as usize)
            .zip(groups.iter().map(|g| *g as usize));
        match (self, values) {
            (Self::Count(counts), None) => {
                for g in groups {
                    counts[*g as usize] += weight;
                }
            }
            (Self::Count(counts), Some(values)) => {
                for (r, g) in rows {
                    counts[g] += i64::from(!values.is_null(r)) * weight;
                }
            }
            (Self::SumInt(sums, any), Some(Values::Ints(v, n))) => {
                for (r, g) in rows {
                    if !n[r] {
                        sums[g] += i128::from(v[r]) * i128::from(weight);
                        any[g] += weight;
                    }
                }
            }
            (Self::SumFloat(sums, any), Some(Values::Floats(v, n))) => {
                #[allow(clippy::cast_precision_loss)]
                let w = weight as f64;
                for (r, g) in rows {
                    if !n[r] {
                        sums[g] += v[r] * w;
                        any[g] += weight;
                    }
                }
            }
            (Self::AvgInt(sums, counts), Some(Values::Ints(v, n))) => {
                for (r, g) in rows {
                    if !n[r] {
                        sums[g] += i128::from(v[r]) * i128::from(weight);
                        counts[g] += weight;
                    }
                }
            }
            (Self::AvgFloat(sums, counts), Some(Values::Floats(v, n))) => {
                #[allow(clippy::cast_precision_loss)]
                let w = weight as f64;
                for (r, g) in rows {
                    if !n[r] {
                        sums[g] += v[r] * w;
                        counts[g] += weight;
                    }
                }
            }
            (Self::Min(current), Some(values)) => {
                for (r, g) in rows {
                    keep(&mut current[g], values.cell(r), ranks.arg.as_deref(), true);
                }
            }
            (Self::Max(current), Some(values)) => {
                for (r, g) in rows {
                    keep(&mut current[g], values.cell(r), ranks.arg.as_deref(), false);
                }
            }
            (Self::Arg(max, best), Some(values)) => {
                let Some(by) = by else { return };
                for (r, g) in rows {
                    keep_by(&mut best[g], (by.cell(r), values.cell(r)), ranks, *max);
                }
            }
            (Self::DistinctCodes(sets), Some(Values::Codes(c))) => {
                // sorted (group, code) pairs union into each group's bitmap
                // far faster than one random insert per row
                let mut pairs: Vec<u64> = rows
                    .filter(|(r, _)| c[*r] != 0)
                    .map(|(r, g)| (g as u64) << 32 | u64::from(c[r]))
                    .collect();
                pairs.sort_unstable();
                pairs.dedup();
                for run in pairs.chunk_by(|a, b| a >> 32 == b >> 32) {
                    #[allow(clippy::cast_possible_truncation)]
                    let codes = run.iter().map(|p| *p as u32);
                    if let Ok(found) = RoaringBitmap::from_sorted_iter(codes) {
                        sets[(run[0] >> 32) as usize] |= found;
                    }
                }
            }
            (Self::DistinctNumbers(sets), Some(Values::Ints(v, n))) => {
                for (r, g) in rows {
                    if !n[r] {
                        sets[g].insert(v[r]);
                    }
                }
            }
            (Self::DistinctNumbers(sets), Some(Values::Floats(v, n))) => {
                for (r, g) in rows {
                    if !n[r] {
                        sets[g].insert(float_part(v[r]));
                    }
                }
            }
            #[allow(clippy::cast_precision_loss)]
            (Self::Quantile(counted), Some(Values::Ints(v, n))) => {
                for (r, g) in rows {
                    if !n[r] {
                        counted[g].add(v[r] as f64);
                    }
                }
            }
            (Self::Quantile(counted), Some(Values::Floats(v, n))) => {
                for (r, g) in rows {
                    if !n[r] {
                        counted[g].add(v[r]);
                    }
                }
            }
            #[allow(clippy::cast_precision_loss)]
            (Self::Moments(moments), Some(Values::Ints(v, n))) => {
                for (r, g) in rows {
                    if !n[r] {
                        moments[g].add(v[r] as f64);
                    }
                }
            }
            (Self::Moments(moments), Some(Values::Floats(v, n))) => {
                for (r, g) in rows {
                    if !n[r] {
                        moments[g].add(v[r]);
                    }
                }
            }
            _ => {}
        }
    }

    /// [`Self::update`] with computed values, one per row of `groups`.
    fn update_computed(&mut self, groups: &[u32], values: &Column, weight: i64) {
        let groups = groups.iter().map(|g| *g as usize);
        match (self, values) {
            (Self::Count(counts), Column::Exact(_, n) | Column::Floats(_, n)) => {
                for (g, n) in groups.zip(n) {
                    counts[g] += i64::from(!n) * weight;
                }
            }
            (Self::SumInt(sums, any) | Self::AvgInt(sums, any), Column::Exact(v, n)) => {
                for ((g, v), n) in groups.zip(v).zip(n) {
                    if !n {
                        sums[g] += v * i128::from(weight);
                        any[g] += weight;
                    }
                }
            }
            (Self::SumFloat(sums, any) | Self::AvgFloat(sums, any), Column::Floats(v, n)) => {
                #[allow(clippy::cast_precision_loss)]
                let w = weight as f64;
                for ((g, v), n) in groups.zip(v).zip(n) {
                    if !n {
                        sums[g] += v * w;
                        any[g] += weight;
                    }
                }
            }
            _ => {}
        }
    }

    /// Fold group `from` of `other` into group `into`.
    fn merge(&mut self, into: usize, other: &mut Self, from: usize, ranks: &Ranks) {
        match (self, other) {
            (Self::Count(a), Self::Count(b)) => a[into] += b[from],
            (Self::SumInt(s, a), Self::SumInt(t, b)) => {
                s[into] += t[from];
                a[into] += b[from];
            }
            (Self::SumFloat(s, a), Self::SumFloat(t, b)) => {
                s[into] += t[from];
                a[into] += b[from];
            }
            (Self::AvgInt(s, c), Self::AvgInt(t, d)) => {
                s[into] += t[from];
                c[into] += d[from];
            }
            (Self::AvgFloat(s, c), Self::AvgFloat(t, d)) => {
                s[into] += t[from];
                c[into] += d[from];
            }
            (Self::Min(a), Self::Min(b)) => {
                if let Some(cell) = b[from] {
                    keep(&mut a[into], cell, ranks.arg.as_deref(), true);
                }
            }
            (Self::Max(a), Self::Max(b)) => {
                if let Some(cell) = b[from] {
                    keep(&mut a[into], cell, ranks.arg.as_deref(), false);
                }
            }
            (Self::DistinctCodes(a), Self::DistinctCodes(b)) => {
                a[into] |= std::mem::take(&mut b[from]);
            }
            (Self::DistinctNumbers(a), Self::DistinctNumbers(b)) => {
                let taken = std::mem::take(&mut b[from]);
                a[into].extend(taken);
            }
            (Self::Quantile(a), Self::Quantile(b)) => {
                let taken = std::mem::take(&mut b[from]);
                a[into].merge(taken);
            }
            (Self::Moments(a), Self::Moments(b)) => {
                let taken = std::mem::take(&mut b[from]);
                a[into].merge(taken);
            }
            (Self::Arg(max, a), Self::Arg(_, b)) => {
                if let Some(row) = b[from] {
                    keep_by(&mut a[into], row, ranks, *max);
                }
            }
            _ => {}
        }
    }

    #[allow(clippy::cast_precision_loss)]
    fn finish(&mut self, group: usize, agg: &Agg, reads: &[Read]) -> Scalar {
        let read = agg.arg.map(|a| &reads[a]);
        let scale = match (
            agg.computed.as_ref().map(|c| c.ty),
            read.map(|r| r.layout.column_type),
        ) {
            (Some(Type::Decimal(scale)), _) | (None, Some(ColumnType::Decimal { scale, .. })) => {
                scale
            }
            _ => 0,
        };
        match self {
            Self::Count(v) => Scalar::Int(v[group]),
            Self::SumInt(_, any) | Self::SumFloat(_, any) if any[group] == 0 => Scalar::Null,
            Self::SumInt(s, _) => match agg.ty {
                Type::Decimal(scale) => Scalar::Decimal(s[group], scale),
                _ => i64::try_from(s[group]).map_or(Scalar::Float(s[group] as f64), Scalar::Int),
            },
            Self::SumFloat(s, _) => Scalar::Float(s[group]),
            Self::AvgInt(_, c) | Self::AvgFloat(_, c) if c[group] == 0 => Scalar::Null,
            Self::AvgInt(s, c) => {
                Scalar::Float(s[group] as f64 / 10f64.powi(i32::from(scale)) / c[group] as f64)
            }
            Self::AvgFloat(s, c) => Scalar::Float(s[group] / c[group] as f64),
            Self::Min(v) | Self::Max(v) => match (v[group], read) {
                (Some(cell), Some(read)) => cell_scalar(read, cell),
                _ => Scalar::Null,
            },
            Self::Arg(_, v) => match (v[group], read) {
                (Some((_, cell)), Some(read)) => cell_scalar(read, cell),
                _ => Scalar::Null,
            },
            Self::DistinctCodes(v) => {
                Scalar::Int(i64::try_from(v[group].len()).unwrap_or(i64::MAX))
            }
            Self::DistinctNumbers(v) => {
                Scalar::Int(i64::try_from(v[group].len()).unwrap_or(i64::MAX))
            }
            // raw values: a decimal's scaled integers, divided back here
            Self::Quantile(v) => v[group]
                .quantile(agg.fraction.unwrap_or(500_000))
                .map_or(Scalar::Null, |q| {
                    Scalar::Float(q / 10f64.powi(i32::from(scale)))
                }),
            Self::Moments(v) => v[group]
                .scaled(10f64.powi(-i32::from(scale)))
                .finish(agg.func)
                .map_or(Scalar::Null, Scalar::Float),
        }
    }
}

/// Keep the smaller (`min`) or larger of `current` and `cell`; codes compare
/// by their value's rank.
fn keep(current: &mut Option<Cell>, cell: Cell, ranks: Option<&[u32]>, min: bool) {
    let less = |a: Cell, b: Cell| match (a, b) {
        (Cell::Int(x), Cell::Int(y)) => x < y,
        (Cell::Float(x), Cell::Float(y)) => x < y,
        (Cell::Code(x), Cell::Code(y)) => {
            ranks.is_some_and(|r| r.get(x as usize) < r.get(y as usize))
        }
        _ => false,
    };
    if cell == Cell::Null {
        return;
    }
    let replace = match *current {
        None => true,
        Some(c) if min => less(cell, c),
        Some(c) => less(c, cell),
    };
    if replace {
        *current = Some(cell);
    }
}

/// How two cells of one read compare, codes by their value's rank.
fn order(a: Cell, b: Cell, ranks: Option<&[u32]>) -> std::cmp::Ordering {
    match (a, b) {
        (Cell::Int(x), Cell::Int(y)) => x.cmp(&y),
        (Cell::Float(x), Cell::Float(y)) => x.partial_cmp(&y).unwrap_or_else(|| x.total_cmp(&y)),
        (Cell::Code(x), Cell::Code(y)) if x != y => ranks.map_or(std::cmp::Ordering::Equal, |r| {
            r.get(x as usize).cmp(&r.get(y as usize))
        }),
        _ => std::cmp::Ordering::Equal,
    }
}

/// Keep the (by, value) that comes last (`max`) or first: by `by`, then by
/// the value, so ties have one answer, as on the general path.
fn keep_by(best: &mut Option<(Cell, Cell)>, row: (Cell, Cell), ranks: &Ranks, max: bool) {
    if row.0 == Cell::Null || row.1 == Cell::Null {
        return;
    }
    let better = best.is_none_or(|(by, value)| {
        let order = order(row.0, by, ranks.by.as_deref())
            .then_with(|| order(row.1, value, ranks.arg.as_deref()));
        if max { order.is_gt() } else { order.is_lt() }
    });
    if better {
        *best = Some(row);
    }
}

/// A cell of `read` as a value.
fn cell_scalar(read: &Read, cell: Cell) -> Scalar {
    match cell {
        Cell::Null => Scalar::Null,
        Cell::Code(code) => read.code_value(code),
        Cell::Int(v) => scalar(Value::from_i64(read.layout.column_type, v)),
        Cell::Float(f) => Scalar::Float(f),
    }
}

/// Largest shared bitset for a distinct count, in bits (32 MiB).
const BITSET_LIMIT: usize = 1 << 28;

/// `COUNT(DISTINCT code)` for every dense group at once: bit
/// `group * space + code`, set by every scanning task. Cheaper than
/// per-task sets merged afterwards when the code space is moderate.
///
/// Counts per group are kept as bits go from 0 to 1, so reading them costs
/// nothing, and a result kept across epochs only pays for the bits its new
/// rows set.
///
/// Small bitsets are filled per thread (threads writing one small bitset
/// would fight over its cache lines), in pages allocated as rows touch
/// them and merged into `words` when counts are read. Large ones are shared:
/// a task doesn't set bits as it scans but collects their positions into
/// [`Pending`] buckets by range, and sets them a bucket at a time, each
/// bucket's slice small enough to stay in cache.
struct Bitset {
    space: usize,
    /// Bucket of a bit: `bit >> shift`.
    shift: u32,
    words: Vec<AtomicU64>,
    /// One per bucket: whoever holds it owns that slice of `words`, so
    /// setting bits there needs no atomic read-modify-write.
    locks: Vec<std::sync::Mutex<()>>,
    /// Dimensions the counted code determines, folded out of the group.
    folded: Option<Folded>,
    /// Per worker thread, for small bitsets: pages of private bits.
    private: Option<Vec<std::sync::Mutex<Pages>>>,
    /// Distinct codes per (dense) group so far.
    counts: Vec<AtomicI64>,
}

/// One thread's private bits, in pages allocated as rows touch them.
type Pages = Vec<Option<Box<[u64]>>>;

/// Bytes all private bitsets of one distinct count may take together.
const PRIVATE_BYTES: usize = 64 << 20;
/// Words per private page (32 KiB).
const PAGE: usize = 1 << 12;

/// When a dimension is reached through the very key being counted (region
/// through `customer_id`, for `COUNT(DISTINCT customer_id)`), a code can
/// only ever fall in one value of that dimension. The bitset then leaves
/// those dimensions out of its group index, which makes it many times
/// smaller (it fits in cache where the full one didn't), and puts them back
/// when counting: each set bit's code says which group it belongs to.
struct Folded {
    /// Dense group id → id without the determined dimensions.
    reduce: Vec<u32>,
    /// Reduced id → dense group id, determined dimensions' parts at 0.
    expand: Vec<usize>,
    /// Per determined dimension: its stride in the dense id, and the
    /// relationship map giving its code from the counted code.
    determined: Vec<(usize, Arc<Map>)>,
}

/// Bit positions a task has yet to set, by bucket.
#[derive(Default)]
struct Pending {
    buckets: Vec<Vec<u32>>,
    count: usize,
}

/// Buckets of a [`Bitset`], at most.
const BUCKETS: usize = 64;
/// Positions a task collects before setting them.
const PENDING: usize = 1 << 17;

impl Bitset {
    fn new(groups: usize, space: usize, folded: Option<Folded>) -> Self {
        let rows = folded.as_ref().map_or(groups, |f| f.expand.len());
        let bits = rows * space;
        // at least 6: a word (64 bits) always lies in one bucket
        let shift = (usize::BITS - bits.leading_zeros())
            .saturating_sub(BUCKETS.trailing_zeros())
            .max(6);
        Self {
            space,
            shift,
            // zeroed in parallel: tens of megabytes, touched for the first time
            words: (0..bits.div_ceil(64))
                .into_par_iter()
                .map(|_| AtomicU64::new(0))
                .collect(),
            locks: (0..=BUCKETS).map(|_| std::sync::Mutex::new(())).collect(),
            folded,
            private: {
                let threads = rayon::current_num_threads();
                // debug builds (tests) take both ways on small data
                let fits = if cfg!(debug_assertions) {
                    space.is_multiple_of(2)
                } else {
                    threads * bits.div_ceil(64) * 8 <= PRIVATE_BYTES
                };
                fits.then(|| {
                    (0..threads)
                        .map(|_| std::sync::Mutex::new(Vec::new()))
                        .collect()
                })
            },
            counts: (0..groups).map(|_| AtomicI64::new(0)).collect(),
        }
    }

    fn bytes(&self) -> usize {
        let private: usize = self
            .private
            .iter()
            .flatten()
            .map(|p| {
                p.lock()
                    .map_or(0, |p| p.iter().flatten().count() * PAGE * 8)
            })
            .sum();
        self.words.len() * 8 + private + self.counts.len() * 8
    }

    /// The dense group bit `bit` counts for.
    fn group(&self, bit: usize) -> usize {
        let (row, code) = (bit / self.space, bit % self.space);
        match &self.folded {
            None => row,
            Some(folded) => {
                folded.expand[row]
                    + folded
                        .determined
                        .iter()
                        .map(|(stride, map)| stride * map.code(code) as usize)
                        .sum::<usize>()
            }
        }
    }

    /// Set `new` in word `at` (which must hold none of them yet) and count
    /// its bits into `local` (by group). Only one task writes a word at a
    /// time (bucket locks, or one task per page).
    fn set(&self, at: usize, new: u64, local: &mut [i64]) {
        let word = &self.words[at];
        word.store(word.load(Ordering::Relaxed) | new, Ordering::Relaxed);
        let mut bits = new;
        while bits != 0 {
            let bit = at * 64 + bits.trailing_zeros() as usize;
            bits &= bits - 1;
            if let Some(n) = local.get_mut(self.group(bit)) {
                *n += 1;
            }
        }
    }

    /// Add a task's counts to the shared ones: once per task, not per bit,
    /// or every thread would fight over a handful of counters.
    fn add(&self, local: &[i64]) {
        for (n, l) in self.counts.iter().zip(local) {
            if *l != 0 {
                n.fetch_add(*l, Ordering::Relaxed);
            }
        }
    }

    /// Move every private page into `words`, counting what's new.
    fn gather(&self) {
        let Some(private) = &self.private else { return };
        // pages by index: one task per index, so no word has two writers
        let mut pages: HashMap<usize, Vec<Box<[u64]>>> = HashMap::new();
        for mine in private {
            let mut mine = mine
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for (index, page) in mine.iter_mut().enumerate() {
                if let Some(page) = page.take() {
                    pages.entry(index).or_default().push(page);
                }
            }
        }
        pages.into_par_iter().for_each(|(index, pages)| {
            let mut local = vec![0i64; self.counts.len()];
            for i in 0..PAGE {
                let at = index * PAGE + i;
                let Some(word) = self.words.get(at) else {
                    break;
                };
                let old = word.load(Ordering::Relaxed);
                let new = pages.iter().fold(0, |w, p| w | p[i]) & !old;
                if new != 0 {
                    self.set(at, new, &mut local);
                }
            }
            self.add(&local);
        });
    }

    /// The distinct count of every dense group.
    fn counts(&self) -> Vec<i64> {
        self.gather();
        self.counts
            .iter()
            .map(|n| n.load(Ordering::Relaxed))
            .collect()
    }

    fn insert(&self, rows: &[u32], groups: &[u32], codes: &[u32], pending: &mut Pending) {
        if let Some(private) = &self.private {
            let mine = &private[rayon::current_thread_index().unwrap_or(0) % private.len()];
            // only this thread takes its lock: it is never contended
            let mut pages = mine
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if pages.is_empty() {
                pages.resize_with(self.words.len().div_ceil(PAGE), || None);
            }
            for (r, g) in rows.iter().zip(groups) {
                let code = codes[*r as usize];
                if code == 0 {
                    continue;
                }
                let g = self.folded.as_ref().map_or(*g, |f| f.reduce[*g as usize]);
                let bit = g as usize * self.space + code as usize;
                let (word, offset) = (bit / 64, bit % 64);
                let page =
                    pages[word / PAGE].get_or_insert_with(|| vec![0u64; PAGE].into_boxed_slice());
                page[word % PAGE] |= 1 << offset;
            }
            return;
        }
        if pending.buckets.is_empty() {
            pending.buckets = (0..=BUCKETS).map(|_| Vec::new()).collect();
        }
        for (r, g) in rows.iter().zip(groups) {
            let code = codes[*r as usize];
            if code == 0 {
                continue;
            }
            let g = self.folded.as_ref().map_or(*g, |f| f.reduce[*g as usize]);
            // < BITSET_LIMIT, so it fits
            #[allow(clippy::cast_possible_truncation)]
            let bit = (g as usize * self.space + code as usize) as u32;
            pending.buckets[(bit >> self.shift) as usize].push(bit);
        }
        pending.count += rows.len();
        if pending.count >= PENDING {
            self.flush(pending);
        }
    }

    /// Set every pending bit.
    fn flush(&self, pending: &mut Pending) {
        let mut local = vec![0i64; self.counts.len()];
        for (bucket, lock) in pending.buckets.iter_mut().zip(&self.locks) {
            if bucket.is_empty() {
                continue;
            }
            // nothing guarded can be left half-done: a poisoned lock is fine
            let _owned = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for bit in bucket.drain(..) {
                let (at, mask) = (bit as usize / 64, 1u64 << (bit % 64));
                // a bucket's words are only written under its lock, and a
                // word never straddles two buckets (`shift` >= 6)
                if self.words[at].load(Ordering::Relaxed) & mask == 0 {
                    self.set(at, mask, &mut local);
                }
            }
        }
        self.add(&local);
        pending.count = 0;
    }
}

/// Groups found so far, and every aggregate's values for them.
struct Partial {
    /// Group id → key (sparse groups only; dense ids are their own key).
    keys: Vec<Key>,
    lookup: hashbrown::HashMap<Key, u32>,
    /// Rows counted per group (a group with none left isn't output).
    rows: Vec<i64>,
    states: Vec<State>,
}

const DAY: i64 = 86_400_000_000;

/// Days truncated to a calendar part, memoized.
fn truncate(part: Part, days: i64, memo: &mut hashbrown::HashMap<(Part, i64), i64>) -> i64 {
    *memo.entry((part, days)).or_insert_with(|| {
        i32::try_from(days)
            .ok()
            .and_then(date_from_days)
            .map_or(days, |d| i64::from(days_from_date(trunc_date(part, d))))
    })
}

/// The bucket of a timestamp: in days for a calendar part, in microseconds
/// for a shorter one.
fn bucket(part: Part, micros: i64, memo: &mut hashbrown::HashMap<(Part, i64), i64>) -> i64 {
    if part.is_calendar() {
        truncate(part, micros.div_euclid(DAY), memo)
    } else {
        trunc_micros(part, micros)
    }
}

/// Combinations of group parts one morsel may span to be numbered through a
/// table; past it, every row looks its key up by hash.
const CELLS: usize = 1 << 14;
/// A cell whose group isn't known yet.
const UNKNOWN: u32 = u32::MAX;

/// One morsel's rows, numbered by group without hashing each: every
/// dimension's values, less the smallest, make a small *cell* number, and
/// only the first row of a cell looks its group up. Cells are finer than
/// groups (a day each, for months), which costs a lookup per day, not a
/// truncation per row.
#[derive(Default)]
struct Cells {
    /// Per selected row.
    of: Vec<u32>,
    /// Group id by cell, or [`UNKNOWN`].
    ids: Vec<u32>,
    /// Values in whole units, for the dimension being numbered.
    units: Vec<i64>,
}

/// `values` at `sel` in whole units of `U` (rounded down).
fn whole<const U: i64>(values: &[i64], sel: &[u32], out: &mut Vec<i64>) {
    out.extend(sel.iter().map(|r| values[*r as usize].div_euclid(U)));
}

/// What a plan reads related and derived values through, per read.
#[derive(Clone, Default)]
pub(crate) struct Inputs {
    maps: Vec<Option<Arc<Map>>>,
    derived: Vec<Option<Arc<DerivedDict>>>,
    /// Codes the foreign key of each map had, NULL included: no row read
    /// so far holds a later one.
    keys: Vec<usize>,
}

/// Reusable buffers of one scanning task.
#[derive(Default)]
pub(crate) struct Scratch {
    /// Decoded values per read, reused from morsel to morsel.
    buffers: Vec<Values>,
    loaded: Vec<bool>,
    sel: Vec<u32>,
    groups: Vec<u32>,
    filtered_sel: Vec<u32>,
    filtered_groups: Vec<u32>,
    /// Per aggregate: distinct-count bits not set yet.
    pending: Vec<Pending>,
    memo: hashbrown::HashMap<(Part, i64), i64>,
    cells: Cells,
    text: TextScratch,
}

impl Scratch {
    /// The rows [`Prepared::select`] left, as offsets in its morsel.
    pub(crate) fn selected(&self) -> &[u32] {
        &self.sel
    }
}

/// Buffers of a text search, reused from morsel to morsel.
#[derive(Default)]
pub(crate) struct TextScratch {
    /// A morsel's text, lowercased.
    folded: Vec<u8>,
    bits: Vec<u64>,
}

/// Whether bit `r` is set.
#[inline]
fn bit(bits: &[u64], r: u32) -> bool {
    bits.get(r as usize / 64)
        .is_some_and(|w| w & (1 << (r % 64)) != 0)
}

/// A morsel's hits of `needle` in a string column: bit `r` for its row `r`.
/// With the hits of a needle it narrows built for the morsel, only those
/// rows are searched.
fn morsel_hits(
    column: &ColumnData,
    needle: &Needle,
    wider: Option<&[u64]>,
    rows: Range<usize>,
    scratch: &mut Vec<u8>,
) -> Box<[u64]> {
    let mut bits = vec![0u64; rows.len().div_ceil(64)];
    let ColumnData::Str {
        bytes,
        offsets,
        nulls,
    } = column
    else {
        // a column added since (all NULL) holds nothing to find
        return bits.into();
    };
    match wider {
        Some(wider) => {
            for r in 0..u32::try_from(rows.len()).unwrap_or(u32::MAX) {
                if bit(wider, r) {
                    let at = rows.start + r as usize;
                    let text = &bytes[offsets[at] as usize..offsets[at + 1] as usize];
                    if needle.is_in(text) {
                        bits[r as usize / 64] |= 1 << (r % 64);
                    }
                }
            }
        }
        None => needle.search(bytes, offsets, rows.clone(), scratch, &mut bits),
    }
    // NULLs are stored as empty strings, which only the empty needle is in
    if let Some(nulls) = nulls
        && needle.folded().is_empty()
    {
        for r in 0..rows.len() {
            if nulls.get(rows.start + r) {
                bits[r / 64] &= !(1 << (r % 64));
            }
        }
    }
    bits.into()
}

/// Keep the rows of `sel` (offsets from `rows.start`) whose text in
/// `column` contains `needle`. Cached bits are used when built; otherwise a
/// whole morsel is searched and cached, unless few rows are left, which are
/// then searched one at a time.
fn search(
    column: &ColumnData,
    needle: &Needle,
    hits: Option<&TextHits>,
    rows: Range<usize>,
    sel: &mut Vec<u32>,
    scratch: &mut TextScratch,
) {
    if sel.is_empty() {
        return;
    }
    if let Some(bits) = hits.and_then(|h| h.built(rows.start)) {
        return compact(sel, |r| bit(bits, r));
    }
    // a needle this one narrows: only its hits need searching, one at a
    // time, which beats a search of the morsel only when they are few
    let wider = hits
        .and_then(|h| h.wider.as_ref())
        .and_then(|w| w.built(rows.start))
        .filter(|w| {
            let found: u32 = w.iter().map(|word| word.count_ones()).sum();
            (found as usize) * SPARSE < rows.len()
        });
    let sparse = sel.len() * SPARSE < rows.len();
    if sparse {
        let ColumnData::Str { bytes, offsets, .. } = column else {
            sel.clear();
            return;
        };
        let start = rows.start;
        // NULLs are empty: only the empty needle is in them, and then the
        // bitmap decides
        let nulls = |r: u32| match column {
            ColumnData::Str { nulls: Some(n), .. } => n.get(start + r as usize),
            _ => false,
        };
        return compact(sel, |r| {
            let at = start + r as usize;
            wider.is_none_or(|w| bit(w, r))
                && !nulls(r)
                && needle.is_in(&bytes[offsets[at] as usize..offsets[at + 1] as usize])
        });
    }
    if let Some(hits) = hits {
        if let Some(bits) = hits.chunk(rows.start, || {
            morsel_hits(column, needle, wider, rows.clone(), &mut scratch.folded)
        }) {
            compact(sel, |r| bit(bits, r));
        }
    } else {
        scratch.bits = morsel_hits(column, needle, None, rows, &mut scratch.folded).into_vec();
        let bits = &scratch.bits;
        compact(sel, |r| bit(bits, r));
    }
}

impl Prepared<'_> {
    fn empty(&self) -> Partial {
        let groups = self
            .dense
            .as_ref()
            .map_or(0, |spaces| spaces.iter().product());
        let mut states: Vec<State> = self
            .aggs
            .iter()
            .map(|a| State::new(a, &self.reads))
            .collect();
        for state in &mut states {
            state.grow(groups);
        }
        Partial {
            keys: Vec::new(),
            lookup: hashbrown::HashMap::new(),
            rows: vec![0; groups],
            states,
        }
    }

    /// Decode read `read` for `rows` of a segment into `out`: every row, or
    /// only the rows in `sel` (relative to `rows.start`) when they are few.
    /// Other rows then hold arbitrary values, and nothing reads them.
    /// [`Prepared::load_codes`], then a derived field's base codes mapped
    /// to its own (related fields' maps are derived already).
    #[allow(clippy::too_many_arguments)]
    fn load(
        &self,
        view: &SegmentView,
        segment: usize,
        read: usize,
        rows: Range<usize>,
        sel: &[u32],
        out: &mut Values,
    ) {
        self.load_codes(view, segment, read, rows.clone(), sel, out);
        let read = &self.reads[read];
        if let (Some(shift), Values::Ints(values, _)) = (read.shift, &mut *out) {
            let sparse = sel.len() * SPARSE < rows.len();
            move_in_time(shift, read.ty, values.as_mut_slice(), sparse.then_some(sel));
        }
        if let (None, Some(derived), Values::Codes(codes)) = (&read.gathered, &read.derived, out) {
            let to = |code: u32| derived.map.get(code as usize).copied().unwrap_or(0);
            if sel.len() * SPARSE < rows.len() {
                for r in sel {
                    codes[*r as usize] = to(codes[*r as usize]);
                }
            } else {
                for c in codes.iter_mut() {
                    *c = to(*c);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn load_codes(
        &self,
        view: &SegmentView,
        segment: usize,
        read: usize,
        rows: Range<usize>,
        sel: &[u32],
        out: &mut Values,
    ) {
        let read = &self.reads[read];
        let column = &view.data.columns[read.column];
        let sparse = sel.len() * SPARSE < rows.len();
        if let (Some(joined), Some(map), Values::Codes(out)) =
            (&read.joined, &read.gathered, &mut *out)
            && let Some(chunk) = joined
                .get(segment)
                .and_then(|j| j.chunk(rows.start, || map.narrow_rows(column, rows.clone())))
        {
            return widen(chunk, sparse.then_some(sel), out);
        }
        if sparse {
            return sparse_into(column, read, rows, sel, out);
        }
        match &read.gathered {
            Some(map) => follow_into(column, map, rows, out),
            None => decode_into(column, rows, out),
        }
    }

    /// Whether some condition rules out every row of a morsel, going by the
    /// min and max of its segment, or its own when a scan has noted them.
    fn skips(&self, view: &SegmentView, segment: usize, start: usize) -> bool {
        self.conditions.iter().any(|(read, test, bounds)| {
            let column = &view.data.columns[self.reads[*read].column];
            match bounds {
                Bounds::None => false,
                Bounds::Ints(zones) => {
                    column.range().is_some_and(|range| outside(test, range))
                        || zones
                            .as_ref()
                            .and_then(|z| z.get(segment)?.get(start))
                            .is_some_and(|zone| match zone {
                                Zone::Nulls => true,
                                Zone::Between(min, max) => outside(test, (min, max)),
                            })
                }
                Bounds::Codes(passing) => column.range().is_some_and(|(min, max)| {
                    let at = passing.partition_point(|code| i64::from(*code) < min);
                    passing.get(at).is_none_or(|code| i64::from(*code) > max)
                }),
            }
        })
    }

    /// The rows of a morsel `task` counts that pass every condition, as
    /// offsets from `rows.start`, into `scratch.sel`: live rows from the
    /// task's start (or its deleted ones). The reads the conditions needed
    /// are left decoded in `scratch.buffers`.
    pub(crate) fn select(
        &self,
        table: &TableSnapshot,
        segment: usize,
        rows: Range<usize>,
        task: &Task,
        scratch: &mut Scratch,
    ) {
        let view = &table.segments[segment];
        // the selection: live rows passing every condition. Columns are
        // decoded as needed: a condition's before it filters, the rest after
        // the conditions, only at the rows left when few are.
        let Scratch {
            buffers,
            loaded,
            sel,
            text,
            ..
        } = scratch;
        if buffers.len() != self.reads.len() {
            *buffers = self.reads.iter().map(|r| Values::empty(r.kind)).collect();
        }
        loaded.clear();
        loaded.resize(self.reads.len(), false);
        sel.clear();
        if self.skips(view, segment, rows.start) {
            return;
        }
        let len = u32::try_from(rows.len()).unwrap_or(u32::MAX);
        let start = u32::try_from(rows.start).unwrap_or(u32::MAX);
        if let Task::Remove(offsets) = task {
            // rows deleted since they were counted: deleted now, so the
            // delete bitmap mustn't drop them
            sel.extend(
                offsets
                    .iter()
                    .filter(|o| (start..start + len).contains(o))
                    .map(|o| o - start),
            );
        } else if view.deletes.is_empty() {
            sel.extend(0..len);
        } else {
            let mut deleted = view
                .deletes
                .range(start..start + len)
                .map(|d| d - start)
                .peekable();
            for row in 0..len {
                if deleted.peek() == Some(&row) {
                    deleted.next();
                } else {
                    sel.push(row);
                }
            }
        }
        if let Task::Add { from } = task
            && *from > rows.start
        {
            let skip = u32::try_from(from - rows.start).unwrap_or(u32::MAX);
            sel.retain(|r| *r >= skip);
        }
        for (read, test, bounds) in &self.conditions {
            if let Test::Text { needle, hits } = test {
                let hits = hits.as_ref().and_then(|h| h.get(segment)).map(|h| &**h);
                let column = &view.data.columns[self.reads[*read].column];
                search(column, needle, hits, rows.clone(), sel, text);
                continue;
            }
            if !loaded[*read] {
                let whole = sel.len() * SPARSE >= rows.len();
                self.load(view, segment, *read, rows.clone(), sel, &mut buffers[*read]);
                loaded[*read] = true;
                // every row was decoded: note the morsel's bounds for the
                // next selection
                if whole
                    && let (Bounds::Ints(Some(zones)), Values::Ints(v, n)) =
                        (bounds, &buffers[*read])
                    && let Some(zones) = zones.get(segment)
                {
                    zones.note(rows.start, || bounds_of(v, n));
                }
            }
            match (test, &buffers[*read]) {
                (Test::Codes(pass), Values::Codes(c)) => {
                    compact(sel, |r| {
                        pass.get(c[r as usize] as usize).copied().unwrap_or(false)
                    });
                }
                (Test::IntIn(set), Values::Ints(v, n)) => {
                    compact(sel, |r| !n[r as usize] && set.contains(&v[r as usize]));
                }
                (Test::IntRange(from, to), Values::Ints(v, n)) => compact(sel, |r| {
                    let (v, n) = (v[r as usize], n[r as usize]);
                    !n & from.is_none_or(|f| v >= f) & to.is_none_or(|t| v < t)
                }),
                (Test::Floats(condition), Values::Floats(v, n)) => {
                    compact(sel, |r| {
                        !n[r as usize] && condition.matches(&Scalar::Float(v[r as usize]))
                    });
                }
                _ => sel.clear(),
            }
        }
    }

    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    fn scan(
        &self,
        partial: &mut Partial,
        table: &TableSnapshot,
        segment: usize,
        rows: Range<usize>,
        task: &Task,
        ranks: &[Ranks],
        shared: &[Option<Bitset>],
        scratch: &mut Scratch,
    ) {
        let view = &table.segments[segment];
        let weight = match task {
            Task::Add { .. } => 1,
            Task::Remove(_) => -1,
        };
        self.select(table, segment, rows.clone(), task, scratch);
        let Scratch {
            buffers,
            loaded,
            sel,
            ..
        } = scratch;
        if sel.is_empty() {
            return;
        }
        for read in 0..self.reads.len() {
            if !loaded[read] && self.reads[read].kind != Kind::Text {
                self.load(view, segment, read, rows.clone(), sel, &mut buffers[read]);
            }
        }
        let values: &[Values] = buffers;

        // group ids
        let groups = &mut scratch.groups;
        groups.clear();
        if let Some(spaces) = &self.dense {
            groups.resize(sel.len(), 0);
            for ((read, _), space) in self.dims.iter().zip(spaces) {
                let Values::Codes(codes) = &values[*read] else {
                    continue;
                };
                let space = u32::try_from(*space).unwrap_or(u32::MAX);
                for (g, r) in groups.iter_mut().zip(sel.iter()) {
                    *g = *g * space + codes[*r as usize];
                }
            }
        } else {
            let (cells, memo) = (&mut scratch.cells, &mut scratch.memo);
            if self.cells(values, sel, cells) {
                for (r, cell) in sel.iter().zip(&cells.of) {
                    let id = &mut cells.ids[*cell as usize];
                    if *id == UNKNOWN {
                        *id = self.group(values, *r as usize, partial, memo);
                    }
                    groups.push(*id);
                }
            } else {
                for r in sel.iter() {
                    groups.push(self.group(values, *r as usize, partial, memo));
                }
            }
        }
        for g in groups.iter() {
            partial.rows[*g as usize] += weight;
        }

        if scratch.pending.len() != self.aggs.len() {
            scratch.pending = self.aggs.iter().map(|_| Pending::default()).collect();
        }
        for (a, (((agg, state), ranks), bits)) in self
            .aggs
            .iter()
            .zip(&mut partial.states)
            .zip(ranks)
            .zip(shared)
            .enumerate()
        {
            let arg = agg.arg.map(|a| &values[a]);
            let (rows, groups): (&[u32], &[u32]) = match &agg.filter {
                None => (sel, groups),
                Some((read, pass)) => {
                    let Values::Codes(codes) = &values[*read] else {
                        continue;
                    };
                    // branch-free, as `compact`
                    let (fs, fg) = (&mut scratch.filtered_sel, &mut scratch.filtered_groups);
                    fs.resize(sel.len(), 0);
                    fg.resize(sel.len(), 0);
                    let mut kept = 0;
                    for (r, g) in sel.iter().zip(groups.iter()) {
                        fs[kept] = *r;
                        fg[kept] = *g;
                        kept += usize::from(
                            pass.get(codes[*r as usize] as usize)
                                .copied()
                                .unwrap_or(false),
                        );
                    }
                    fs.truncate(kept);
                    fg.truncate(kept);
                    (&scratch.filtered_sel, &scratch.filtered_groups)
                }
            };
            match (bits, arg) {
                (Some(bits), Some(Values::Codes(codes))) => {
                    bits.insert(rows, groups, codes, &mut scratch.pending[a]);
                }
                _ if agg.computed.is_some() => {
                    if let Some(compute) = &agg.computed {
                        state.update_computed(groups, &compute.eval(values, rows), weight);
                    }
                }
                _ => {
                    let by = agg.by.map(|b| &values[b]);
                    state.update(rows, groups, arg, by, ranks, weight);
                }
            }
        }
    }

    /// Number the rows of `sel` by cell (see [`Cells`]), or `false` when
    /// they span too many.
    fn cells(&self, values: &[Values], sel: &[u32], cells: &mut Cells) -> bool {
        cells.of.clear();
        cells.of.resize(sel.len(), 0);
        let mut count = 1usize;
        for (read, part) in &self.dims {
            let span = match &values[*read] {
                Values::Codes(codes) => {
                    let (min, max) = sel.iter().fold((u32::MAX, 0), |(min, max), r| {
                        let code = codes[*r as usize];
                        (min.min(code), max.max(code))
                    });
                    let span = max.saturating_sub(min) as usize + 1;
                    if count.saturating_mul(span) > CELLS {
                        return false;
                    }
                    let wide = u32::try_from(span).unwrap_or(u32::MAX);
                    for (cell, r) in cells.of.iter_mut().zip(sel) {
                        *cell = *cell * wide + (codes[*r as usize] - min);
                    }
                    span
                }
                Values::Ints(v, nulls) => {
                    let units = &mut cells.units;
                    units.clear();
                    // rows of one unit are always of one group
                    let date = self.reads[*read].layout.column_type == ColumnType::Date;
                    match part {
                        None => whole::<1>(v, sel, units),
                        Some(part) if part.is_calendar() && date => whole::<1>(v, sel, units),
                        Some(part) if part.is_calendar() => whole::<DAY>(v, sel, units),
                        Some(Part::Hour) => whole::<{ DAY / 24 }>(v, sel, units),
                        Some(Part::Minute) => whole::<{ DAY / 1440 }>(v, sel, units),
                        Some(_) => return false,
                    }
                    let (min, max) =
                        units
                            .iter()
                            .zip(sel)
                            .fold((i64::MAX, i64::MIN), |(min, max), (u, r)| {
                                if nulls[*r as usize] {
                                    (min, max)
                                } else {
                                    (min.min(*u), max.max(*u))
                                }
                            });
                    // NULL is cell 0, the smallest value 1
                    let span = if min > max {
                        Some(1)
                    } else {
                        max.checked_sub(min)
                            .and_then(|s| usize::try_from(s).ok())
                            .and_then(|s| s.checked_add(2))
                    };
                    let Some(span) = span.filter(|s| count.saturating_mul(*s) <= CELLS) else {
                        return false;
                    };
                    let wide = u32::try_from(span).unwrap_or(u32::MAX);
                    for ((cell, u), r) in cells.of.iter_mut().zip(units.iter()).zip(sel) {
                        let part = if nulls[*r as usize] {
                            0
                        } else {
                            u32::try_from(u - min + 1).unwrap_or(0)
                        };
                        *cell = *cell * wide + part;
                    }
                    span
                }
                Values::Floats(..) => return false,
            };
            count *= span;
        }
        cells.ids.clear();
        cells.ids.resize(count, UNKNOWN);
        true
    }

    /// The group row `row` falls in (sparse groups), added when it's new.
    fn group(
        &self,
        values: &[Values],
        row: usize,
        partial: &mut Partial,
        memo: &mut hashbrown::HashMap<(Part, i64), i64>,
    ) -> u32 {
        let key = self.key(values, row, memo);
        if let Some(id) = partial.lookup.get(&key) {
            return *id;
        }
        let id = u32::try_from(partial.keys.len()).unwrap_or(u32::MAX);
        partial.lookup.insert(key, id);
        partial.keys.push(key);
        partial.rows.push(0);
        for state in &mut partial.states {
            state.grow(partial.keys.len());
        }
        id
    }

    /// The group key of row `row` (sparse groups).
    fn key(
        &self,
        values: &[Values],
        row: usize,
        memo: &mut hashbrown::HashMap<(Part, i64), i64>,
    ) -> Key {
        let mut key: Key = ([0; MAX_DIMS], 0);
        for (i, (read, part)) in self.dims.iter().enumerate() {
            let layout = &self.reads[*read].layout;
            let part_value = match (values[*read].cell(row), part) {
                (Cell::Null, _) => None,
                (Cell::Code(c), None) => Some(i64::from(c)),
                // a dictionary-coded date or timestamp: truncate its value
                (Cell::Code(c), Some(part)) => match self.reads[*read].code_value(c) {
                    Scalar::Date(d) => Some(truncate(*part, i64::from(d), memo)),
                    Scalar::Timestamp(m) | Scalar::TimestampTz(m) => Some(bucket(*part, m, memo)),
                    _ => None,
                },
                (Cell::Int(v), None) => Some(v),
                (Cell::Int(v), Some(part)) => Some(if layout.column_type == ColumnType::Date {
                    truncate(*part, v, memo)
                } else {
                    bucket(*part, v, memo)
                }),
                (Cell::Float(f), _) => Some(float_part(f)),
            };
            match part_value {
                Some(v) => key.0[i] = v,
                None => key.1 |= 1 << i,
            }
        }
        key
    }

    fn merge(&self, mut a: Partial, mut b: Partial, ranks: &[Ranks]) -> Partial {
        if self.dense.is_some() {
            // a group no row of `b` touched has nothing to merge (one pass
            // only adds rows or only removes them, so touched ⇔ rows ≠ 0)
            for (group, rows) in b.rows.iter().enumerate() {
                if *rows != 0 {
                    a.rows[group] += rows;
                    for ((into, from), ranks) in a.states.iter_mut().zip(&mut b.states).zip(ranks) {
                        into.merge(group, from, group, ranks);
                    }
                }
            }
            return a;
        }
        for (group, key) in b.keys.iter().enumerate() {
            let target = if let Some(id) = a.lookup.get(key) {
                *id as usize
            } else {
                let id = a.keys.len();
                a.lookup.insert(*key, u32::try_from(id).unwrap_or(u32::MAX));
                a.keys.push(*key);
                a.rows.push(0);
                for state in &mut a.states {
                    state.grow(a.keys.len());
                }
                id
            };
            a.rows[target] += b.rows[group];
            for ((into, from), ranks) in a.states.iter_mut().zip(&mut b.states).zip(ranks) {
                into.merge(target, from, group, ranks);
            }
        }
        a
    }

    /// The value of dimension `i` for a group key part.
    fn dim_value(&self, i: usize, part: i64, null: bool) -> Scalar {
        if null {
            return Scalar::Null;
        }
        let (read, grain) = &self.dims[i];
        let read = &self.reads[*read];
        match (grain, read.kind) {
            (Some(grain), _) if grain.is_calendar() => {
                Scalar::Date(i32::try_from(part).unwrap_or(0))
            }
            (Some(_), _) if read.ty == Type::TimestampTz => Scalar::TimestampTz(part),
            (Some(_), _) => Scalar::Timestamp(part),
            (None, Kind::Codes) => read.code_value(u32::try_from(part).unwrap_or(0)),
            (None, Kind::Ints) => scalar(Value::from_i64(read.layout.column_type, part)),
            (None, Kind::Floats) => Scalar::Float(f64::from_ne_bytes(part.to_ne_bytes())),
            // `prepare` refuses text as a dimension
            (None, Kind::Text) => Scalar::Null,
        }
    }

    /// Shared bitsets for `COUNT(DISTINCT code)` over dense groups, per
    /// aggregate, when they are small enough.
    /// `space` is the code space a bitset must cover; `pad` leaves room
    /// for the dictionary to grow (for a result kept across epochs).
    fn bitsets(&self, pad: bool) -> Vec<Option<Bitset>> {
        self.aggs
            .iter()
            .map(|agg| {
                let groups: usize = self.dense.as_ref()?.iter().product();
                let read = &self.reads[agg.arg?];
                let ok = agg.func == AggFunc::Count && agg.distinct && read.kind == Kind::Codes;
                let space = if pad {
                    padded(code_space(read))
                } else {
                    code_space(read)
                };
                let folded = self.folded(agg.arg?);
                let rows = folded.as_ref().map_or(groups, |f| f.expand.len());
                (ok && rows.checked_mul(space)? <= BITSET_LIMIT)
                    .then(|| Bitset::new(groups, space, folded))
            })
            .collect()
    }

    /// What this plan reads related and derived values through: kept with
    /// an answer, to tell whether it still applies ([`Self::same_reads`]).
    pub(crate) fn inputs(&self) -> Inputs {
        Inputs {
            maps: self.reads.iter().map(|r| r.gathered.clone()).collect(),
            derived: self.reads.iter().map(|r| r.derived.clone()).collect(),
            keys: self.reads.iter().map(|r| r.keys).collect(),
        }
    }

    /// Whether an answer built through `old` reads the same values as this
    /// plan does for every row it counted: relationship maps that say the
    /// same about every key there was then (a new customer has no orders
    /// yet), and derived dictionaries that only grew.
    pub(crate) fn same_reads(&self, old: &Inputs) -> bool {
        let Inputs {
            maps,
            derived,
            keys,
        } = old;
        let same_maps = maps.len() == self.reads.len()
            && keys.len() == self.reads.len()
            && self
                .reads
                .iter()
                .zip(maps)
                .zip(keys)
                .all(|((read, old), keys)| match (&read.gathered, old) {
                    (None, None) => true,
                    (Some(map), Some(old)) => map.agrees(old, *keys),
                    _ => false,
                });
        let same_derived = derived.len() == self.reads.len()
            && self
                .reads
                .iter()
                .zip(derived)
                .all(|(read, old)| match (&read.derived, old) {
                    (None, None) => true,
                    (Some(now), Some(old)) => {
                        Arc::ptr_eq(now, old)
                            || now.map.len() >= old.map.len()
                                && now.map[..old.map.len()] == old.map[..]
                                && (!now.fixed || now.values.starts_with(&old.values))
                    }
                    _ => false,
                });
        same_maps && same_derived
    }

    /// Whether every aggregate can take deleted rows back out.
    fn subtractable(&self) -> bool {
        self.aggs.iter().all(|a| {
            matches!(
                a.func,
                AggFunc::CountStar | AggFunc::Sum | AggFunc::Avg | AggFunc::Count
            ) && !a.distinct
        })
    }

    /// Whether `state` can be brought up to date for this plan: built from
    /// the same relationship maps, derived dictionaries that only grew, and
    /// group and bitset layouts that still have room for every code.
    fn compatible(&self, state: &Incremental, table: &TableSnapshot) -> bool {
        let reads = self.same_reads(&state.inputs);
        let dense = match (&self.dense, &state.dense) {
            (None, None) => true,
            (Some(now), Some(old)) => {
                now.len() == old.len() && now.iter().zip(old).all(|(n, o)| n <= o)
            }
            _ => false,
        };
        let bitsets = self.aggs.iter().zip(&state.shared).all(|(agg, old)| {
            let wanted = self.dense.is_some()
                && agg.func == AggFunc::Count
                && agg.distinct
                && agg.arg.is_some_and(|a| self.reads[a].kind == Kind::Codes);
            match old {
                None => !wanted,
                Some(old) => agg
                    .arg
                    .is_some_and(|a| old.space >= code_space(&self.reads[a])),
            }
        });
        let rows = end(table);
        reads
            && dense
            && bitsets
            && rows >= state.high
            && all_accounted(&state.segments, table)
            && state.shared.len() == self.aggs.len()
    }

    /// The dimensions a distinct count over read `arg` determines (see
    /// [`Folded`]), if any.
    fn folded(&self, arg: usize) -> Option<Folded> {
        let spaces = self.dense.as_ref()?;
        let counted = &self.reads[arg];
        if counted.gathered.is_some() {
            return None;
        }
        // stride of dimension i in `id = id * space + code`
        let strides: Vec<usize> = (0..spaces.len())
            .map(|i| spaces[i + 1..].iter().product())
            .collect();
        let determined: Vec<Option<Arc<Map>>> = self
            .dims
            .iter()
            .map(|(read, _)| {
                let read = &self.reads[*read];
                read.gathered
                    .as_ref()
                    .filter(|map| read.column == counted.column && map.is_codes())
                    .cloned()
            })
            .collect();
        if determined.iter().all(Option::is_none) {
            return None;
        }
        let kept: Vec<usize> = (0..spaces.len())
            .filter(|i| determined[*i].is_none())
            .collect();
        let groups: usize = spaces.iter().product();
        let reduce = (0..groups)
            .map(|g| {
                let id = kept
                    .iter()
                    .fold(0, |id, i| id * spaces[*i] + g / strides[*i] % spaces[*i]);
                u32::try_from(id).unwrap_or(u32::MAX)
            })
            .collect();
        let reduced: usize = kept.iter().map(|i| spaces[*i]).product();
        let expand = (0..reduced)
            .map(|r| {
                let mut rest = r;
                let mut full = 0;
                for i in kept.iter().rev() {
                    full += rest % spaces[*i] * strides[*i];
                    rest /= spaces[*i];
                }
                full
            })
            .collect();
        Some(Folded {
            reduce,
            expand,
            determined: determined
                .into_iter()
                .zip(strides)
                .filter_map(|(map, stride)| map.map(|m| (stride, m)))
                .collect(),
        })
    }

    /// Value ranks, per aggregate, for those that compare dictionary codes.
    fn ranks(&self) -> Vec<Ranks> {
        self.aggs
            .iter()
            .map(|agg| match agg.func {
                AggFunc::Min | AggFunc::Max | AggFunc::ArgMax | AggFunc::ArgMin => Ranks {
                    arg: agg.arg.and_then(|read| self.ranks_of(read)),
                    by: agg.by.and_then(|read| self.ranks_of(read)),
                },
                _ => Ranks::default(),
            })
            .collect()
    }

    /// The rank of every code of a dictionary-coded read, by value.
    fn ranks_of(&self, read: usize) -> Option<Vec<u32>> {
        let read = &self.reads[read];
        if read.kind != Kind::Codes {
            return None;
        }
        let sorted = match &read.derived {
            Some(derived) => {
                let mut codes: Vec<u32> =
                    (1..u32::try_from(derived.values.len()).unwrap_or(u32::MAX)).collect();
                codes.sort_by(|a, b| {
                    derived.values[*a as usize].sort_cmp(&derived.values[*b as usize])
                });
                codes
            }
            None => read
                .dict?
                .sorted_codes(read.layout.column_type == ColumnType::Float64),
        };
        let mut ranks = vec![0u32; sorted.iter().max().map_or(0, |m| *m as usize) + 1];
        for (rank, code) in sorted.iter().enumerate() {
            ranks[*code as usize] = u32::try_from(rank + 1).unwrap_or(u32::MAX);
        }
        Some(ranks)
    }

    /// The answer: (dimension values, aggregate values) per group. With a
    /// `kept` slot (a cached engine), the answer last kept there is brought
    /// up to date when it can be (only rows appended or deleted since are
    /// scanned), and the new one is kept in its place.
    #[allow(clippy::too_many_lines)]
    pub(crate) fn run(
        &mut self,
        table: &TableSnapshot,
        epoch: u64,
        kept: Option<&mut Option<Incremental>>,
    ) -> Vec<(Vec<Scalar>, Vec<Scalar>)> {
        let ranks = self.ranks();
        let keeping = kept.is_some();
        let mut kept = kept;
        let mut state = kept
            .as_mut()
            .and_then(|k| k.take())
            .filter(|s| s.epoch <= epoch && self.compatible(s, table));

        // rows deleted since they were counted, by segment
        let mut removed: Vec<(usize, Vec<u32>)> = Vec::new();
        if let Some(st) = &state {
            for (s, view) in table.segments.iter().enumerate() {
                let start = view.data.start;
                if unchanged(&st.segments, view) {
                    continue;
                }
                let offsets: Vec<u32> = view
                    .deletes
                    .iter()
                    .filter(|d| {
                        let id = start + u64::from(*d);
                        id < st.high && !st.deleted.contains(id)
                    })
                    .collect();
                if !offsets.is_empty() {
                    removed.push((s, offsets));
                }
            }
            if !removed.is_empty() && !self.subtractable() {
                // MIN, MAX and distinct counts can't take rows back out
                state = None;
                removed.clear();
            }
        }
        let mut state = if let Some(st) = state {
            self.dense.clone_from(&st.dense);
            let mut st = st;
            // rows from here on may hold keys only the newer maps know
            let inputs = self.inputs();
            let moved = inputs.maps.iter().zip(&st.inputs.maps).any(|(now, old)| {
                !matches!((now, old), (Some(now), Some(old)) if Arc::ptr_eq(now, old))
                    && now.is_some()
            });
            for (bits, agg) in st.shared.iter_mut().zip(&self.aggs) {
                if moved
                    && let (Some(bits), Some(arg)) = (bits, agg.arg)
                    && let Some(folded) = &mut bits.folded
                    && let Some(now) = self.folded(arg)
                {
                    folded.determined = now.determined;
                }
            }
            st.inputs = inputs;
            st
        } else {
            {
                if keeping && let Some(spaces) = &self.dense {
                    let padded: Vec<usize> = spaces.iter().map(|s| padded(*s)).collect();
                    if padded
                        .iter()
                        .try_fold(1usize, |acc, s| acc.checked_mul(*s))
                        .is_some_and(|n| n <= DENSE_LIMIT)
                    {
                        self.dense = Some(padded);
                    }
                }
                Incremental {
                    epoch,
                    high: 0,
                    deleted: RoaringTreemap::new(),
                    segments: Vec::new(),
                    dense: self.dense.clone(),
                    partial: self.empty(),
                    shared: self.bitsets(keeping),
                    inputs: self.inputs(),
                }
            }
        };

        // the rows to add: everything from the high-water mark on
        let high = state.high;
        let added: Vec<(usize, Range<usize>, Task)> = table
            .segments
            .iter()
            .enumerate()
            .flat_map(|(s, view)| {
                let rows = view.data.rows as usize;
                let from =
                    usize::try_from(high.saturating_sub(view.data.start)).unwrap_or(usize::MAX);
                (0..rows)
                    .step_by(MORSEL)
                    .map(move |start| (s, start..(start + MORSEL).min(rows)))
                    .filter(move |(_, morsel)| morsel.end > from)
                    .map(move |(s, morsel)| (s, morsel, Task::Add { from }))
            })
            .collect();
        let taken: Vec<(usize, Range<usize>, Task)> = removed
            .iter()
            .flat_map(|(s, offsets)| {
                let rows = table.segments[*s].data.rows as usize;
                (0..rows).step_by(MORSEL).filter_map(move |start| {
                    let morsel = start..(start + MORSEL).min(rows);
                    let here: Vec<u32> = offsets
                        .iter()
                        .copied()
                        .filter(|o| morsel.contains(&(*o as usize)))
                        .collect();
                    (!here.is_empty()).then_some((*s, morsel, Task::Remove(here)))
                })
            })
            .collect();

        let shared = std::mem::take(&mut state.shared);
        let pass = |tasks: Vec<(usize, Range<usize>, Task)>| {
            tasks
                .into_par_iter()
                .fold(
                    || (self.empty(), Scratch::default()),
                    |(mut partial, mut scratch), (segment, rows, task)| {
                        self.scan(
                            &mut partial,
                            table,
                            segment,
                            rows,
                            &task,
                            &ranks,
                            &shared,
                            &mut scratch,
                        );
                        (partial, scratch)
                    },
                )
                .map(|(partial, mut scratch)| {
                    for (bits, pending) in shared.iter().zip(&mut scratch.pending) {
                        if let Some(bits) = bits {
                            bits.flush(pending);
                        }
                    }
                    partial
                })
                .reduce(|| self.empty(), |a, b| self.merge(a, b, &ranks))
        };
        let plus = pass(added);
        let minus = pass(taken);
        let partial = std::mem::replace(&mut state.partial, self.empty());
        let partial = self.merge(self.merge(partial, plus, &ranks), minus, &ranks);

        // what's counted now
        for view in table.segments.iter() {
            let start = view.data.start;
            if !unchanged(&state.segments, view) {
                state
                    .deleted
                    .extend(view.deletes.iter().map(|d| start + u64::from(d)));
            }
        }
        state.segments = table
            .segments
            .iter()
            .map(|v| (v.data.start, v.data.rows, Arc::clone(&v.deletes)))
            .collect();
        state.high = table
            .segments
            .iter()
            .map(|v| v.data.start + u64::from(v.data.rows))
            .max()
            .unwrap_or(0)
            .max(high);
        state.epoch = epoch;
        state.partial = partial;
        state.shared = shared;
        let out = self.output(&mut state.partial, &state.shared);
        if let Some(kept) = kept {
            *kept = Some(state);
        }
        out
    }

    /// The answer from a merged partial and distinct-count bitsets.
    fn output(
        &self,
        partial: &mut Partial,
        shared: &[Option<Bitset>],
    ) -> Vec<(Vec<Scalar>, Vec<Scalar>)> {
        // distinct counts per group, counted in parallel
        let groups = partial.rows.len();
        let counts: Vec<Option<Vec<i64>>> = shared
            .iter()
            .map(|bits| bits.as_ref().map(Bitset::counts))
            .collect();
        let mut out = Vec::new();
        for group in 0..groups {
            // without dimensions there is always exactly one row, as in SQL
            if partial.rows[group] == 0 && !self.dims.is_empty() {
                continue;
            }
            let dims: Vec<Scalar> = if let Some(spaces) = &self.dense {
                // undo `id = id * space + code`
                let mut id = group;
                let mut parts = vec![0i64; spaces.len()];
                for (i, space) in spaces.iter().enumerate().rev() {
                    parts[i] = i64::try_from(id % space).unwrap_or(0);
                    id /= space;
                }
                parts
                    .iter()
                    .enumerate()
                    .map(|(i, p)| self.dim_value(i, *p, *p == 0))
                    .collect()
            } else {
                let (parts, nulls) = partial.keys[group];
                (0..self.dims.len())
                    .map(|i| self.dim_value(i, parts[i], nulls & (1 << i) != 0))
                    .collect()
            };
            let values = partial
                .states
                .iter_mut()
                .zip(&self.aggs)
                .zip(&counts)
                .map(|((state, agg), counts)| match counts {
                    Some(counts) => Scalar::Int(counts[group]),
                    None => state.finish(group, agg, &self.reads),
                })
                .collect();
            out.push((dims, values));
        }
        if self.dims.is_empty() && out.is_empty() {
            let mut fresh = self.empty();
            for state in &mut fresh.states {
                state.grow(1);
            }
            let values = fresh
                .states
                .iter_mut()
                .zip(&self.aggs)
                .map(|(s, a)| s.finish(0, a, &self.reads))
                .collect();
            out.push((Vec::new(), values));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tidepool_config::ConfigSet;
    use tidepool_config::ossie::TimeGrain;
    use tidepool_model::{Catalog, compile};
    use tidepool_store::batch::{Shape, json_array};
    use tidepool_store::{Op, Store};

    const EVENTS: &str = "name: events
mode: append
columns:
  at: { type: timestamp, nullable: true }
  day: { type: date }
  n: { type: int64 }
  price: { type: 'decimal(10,2)' }
";
    const MODEL: &str = r#"version: "0.2.0"
name: events
datasets:
  - name: events
    source: events
metrics:
  - name: total
    expression: { dialects: [{ dialect: OSSIE_SQL_2026, expression: "$EXPRESSION" }] }
"#;

    /// Two sealed segments of three morsels, a row a day from 2026-01-01,
    /// and a chunk not sealed yet.
    fn snapshot() -> Snapshot {
        snapshot_of("SUM(events.n)")
    }

    /// [`snapshot`] with this as its metric.
    fn snapshot_of(expression: &str) -> Snapshot {
        let (set, _) = ConfigSet::from_files(vec![
            ("tables/events.yaml".to_string(), EVENTS.to_string()),
            (
                "model.ossie.yaml".to_string(),
                MODEL.replace("$EXPRESSION", expression),
            ),
        ]);
        let model = match compile(&set, &Catalog::default()) {
            (Some(compiled), _) => Arc::new(compiled.model),
            (None, d) => panic!("the model should compile: {d:?}"),
        };
        let Some(spec) = model.table_named("events") else {
            panic!("no table events");
        };
        let rows = MORSEL * 3;
        let mut store = Store::with_seal_rows(Arc::clone(&model), rows);
        let mut last = None;
        for range in [0..rows, rows..rows * 2, rows * 2..rows * 2 + 5] {
            let json: Vec<String> = range
                .map(|i| {
                    let day = date_from_days(20454 + i32::try_from(i).unwrap_or(0));
                    let day = day.map(|d| d.to_string()).unwrap_or_default();
                    format!(
                        r#"{{"at": "{day}T00:00:00", "day": "{day}", "n": 1, "price": "1.50"}}"#
                    )
                })
                .collect();
            let json = format!("[{}]", json.join(","));
            match json_array(spec, Shape::Rows, json.as_bytes()) {
                Ok(batch) => store.apply(spec.id, Op::Write, &batch),
                Err(rejected) => panic!("{rejected:?}"),
            };
            last = store.publish();
        }
        last.unwrap_or_else(|| panic!("expected an epoch"))
    }

    /// The morsels a selection skips, by (segment, morsel), and its answer.
    fn skipped(
        snapshot: &Snapshot,
        caches: Option<&Caches>,
        field: &str,
        condition: Condition,
    ) -> (Vec<(usize, usize)>, Scalar) {
        let model = &snapshot.model;
        let Some(events) = model.table_named("events") else {
            panic!("no table events");
        };
        let mut selection = crate::Selection::default();
        selection.0.insert(
            tidepool_model::ir::FieldRef {
                table: events.id,
                field: field.to_string(),
            },
            condition,
        );
        let query = crate::Query {
            metrics: vec![model.metrics[0].id],
            selection,
            ..crate::Query::default()
        };
        let plan = match crate::plan::plan(model, &query, &|_, s| Ok(s.clone())) {
            Ok(plan) => plan,
            Err(e) => panic!("{e}"),
        };
        let table = snapshot
            .table(events.id)
            .unwrap_or_else(|| panic!("no rows"));
        let mut prepared = prepare(model, snapshot, &plan.anchors[0], caches)
            .unwrap_or_else(|| panic!("the fast path should take it"));
        let answer = prepared.run(table, snapshot.epoch, None)[0].1[0].clone();
        let mut out = Vec::new();
        for (s, view) in table.segments.iter().enumerate() {
            for m in 0..(view.data.rows as usize).div_ceil(MORSEL) {
                if prepared.skips(view, s, m * MORSEL) {
                    out.push((s, m));
                }
            }
        }
        (out, answer)
    }

    /// The days from `from` to before `to`, as `at` or `day` holds them.
    fn days(field: &str, from: usize, to: usize) -> Condition {
        let bound = |i: usize| {
            let day = 20454 + i64::try_from(i).unwrap_or(0);
            Some(if field == "day" {
                Scalar::Date(i32::try_from(day).unwrap_or(0))
            } else {
                Scalar::Timestamp(day * DAY)
            })
        };
        Condition::Range {
            from: bound(from),
            to: bound(to),
        }
    }

    #[test]
    fn a_range_skips_segments_it_cannot_match() {
        let snapshot = snapshot();
        let one = MORSEL * 3;
        for field in ["at", "day"] {
            // the last row of the first segment
            let (skips, answer) = skipped(&snapshot, None, field, days(field, one - 1, one));
            assert_eq!(skips, [(1, 0), (1, 1), (1, 2)], "{field}");
            assert_eq!(answer, Scalar::Int(1));
            // from there into the second: neither is skipped
            let (skips, answer) = skipped(&snapshot, None, field, days(field, one - 1, one + 1));
            assert_eq!((skips, answer), (vec![], Scalar::Int(2)), "{field}");
        }
        let one_day = Condition::In(vec![Scalar::Timestamp((20454 + 1) * DAY)]);
        let (skips, answer) = skipped(&snapshot, None, "at", one_day);
        assert_eq!(skips, [(1, 0), (1, 1), (1, 2)]);
        assert_eq!(answer, Scalar::Int(1));
    }

    #[test]
    fn a_scan_notes_morsel_bounds_the_next_selection_skips_by() {
        let snapshot = snapshot();
        let caches = Caches::new(1 << 20);
        let everything = days("at", 0, MORSEL * 10);
        assert_eq!(
            skipped(&snapshot, Some(&caches), "at", everything).0,
            Vec::new()
        );
        // the second morsel of the first segment only; the open chunk too
        // is skipped by the bounds noted for it
        let (skips, answer) = skipped(
            &snapshot,
            Some(&caches),
            "at",
            days("at", MORSEL, MORSEL * 2),
        );
        assert_eq!(skips, [(0, 0), (0, 2), (1, 0), (1, 1), (1, 2), (2, 0)]);
        assert_eq!(answer, Scalar::Int(i64::try_from(MORSEL).unwrap_or(0)));
    }

    /// Rows of one cell are of one group, whatever the dimensions, and a
    /// morsel spanning too much isn't numbered.
    #[test]
    fn rows_of_a_cell_share_their_group() {
        let snapshot = snapshot();
        let Some(events) = snapshot.model.table_named("events") else {
            panic!("no table events");
        };
        let dim = |field: &str, grain| crate::Dim {
            field: tidepool_model::ir::FieldRef {
                table: events.id,
                field: field.to_string(),
            },
            grain,
            level: None,
        };
        // `at` is -90 min, NULL, 0, 59 min, 60 min, 40 days on; `n` 7 or 9
        let minute = DAY / 1440;
        let at = Values::Ints(
            vec![-90 * minute, 5, 0, 59 * minute, 60 * minute, 40 * DAY],
            vec![false, true, false, false, false, false],
        );
        let n = Values::Ints(vec![7, 7, 9, 9, 9, 9], vec![false; 6]);
        let far = Values::Ints(vec![i64::MIN, 0, 0, 0, 0, i64::MAX], vec![false; 6]);
        let sel = [0, 1, 2, 3, 4, 5];
        for (grain, distinct, expected) in [
            (TimeGrain::Minute, 6, false),
            (TimeGrain::Hour, 5, true),
            (TimeGrain::Day, 4, true),
            (TimeGrain::Month, 4, true),
            (TimeGrain::Year, 3, true),
        ] {
            let query = crate::Query {
                metrics: vec![snapshot.model.metrics[0].id],
                dimensions: vec![dim("at", Some(grain)), dim("n", None)],
                ..crate::Query::default()
            };
            let plan = match crate::plan::plan(&snapshot.model, &query, &|_, s| Ok(s.clone())) {
                Ok(plan) => plan,
                Err(e) => panic!("{e}"),
            };
            let Some(prepared) = prepare(&snapshot.model, &snapshot, &plan.anchors[0], None) else {
                panic!("the fast path should take {grain:?}");
            };
            // values by read, as a scan has them
            let values = |second: &Values| -> Vec<Values> {
                let mut out: Vec<Values> = prepared
                    .reads
                    .iter()
                    .map(|r| Values::empty(r.kind))
                    .collect();
                for ((read, _), from) in prepared.dims.iter().zip([&at, second]) {
                    if let Values::Ints(v, nulls) = from {
                        out[*read] = Values::Ints(v.clone(), nulls.clone());
                    }
                }
                out
            };
            let mut cells = Cells::default();
            assert!(!prepared.cells(&values(&far), &sel, &mut cells));
            let values = values(&n);
            assert_eq!(
                prepared.cells(&values, &sel, &mut cells),
                expected,
                "{grain:?}"
            );
            let mut memo = hashbrown::HashMap::new();
            let keys: Vec<Key> = (0..6)
                .map(|r| prepared.key(&values, r, &mut memo))
                .collect();
            let mut unique = keys.clone();
            unique.sort_unstable();
            unique.dedup();
            assert_eq!(unique.len(), distinct, "{grain:?}");
            if expected {
                for a in 0..6 {
                    for b in 0..6 {
                        if cells.of[a] == cells.of[b] {
                            assert_eq!(keys[a], keys[b], "{grain:?}: rows {a} and {b}");
                        }
                    }
                }
            }
        }
    }

    /// The metrics this path was taught are planned on it, not left to the
    /// general one (which gives the same answers, slowly).
    #[test]
    fn computed_and_arg_metrics_are_fast() {
        for (expression, expected) in [
            ("SUM(events.n * 2 + 1)", Scalar::Int(3 * 83)),
            ("SUM(events.n * events.price)", Scalar::Decimal(12450, 2)),
            ("AVG(events.price - events.n)", Scalar::Float(0.5)),
            ("COUNT(events.n / 0)", Scalar::Int(0)),
            ("ARG_MAX(events.n, events.at)", Scalar::Int(1)),
            ("ARG_MIN(events.day, events.day)", Scalar::Date(20454)),
        ] {
            let snapshot = snapshot_of(expression);
            let query = crate::Query {
                metrics: vec![snapshot.model.metrics[0].id],
                ..crate::Query::default()
            };
            let plan = match crate::plan::plan(&snapshot.model, &query, &|_, s| Ok(s.clone())) {
                Ok(plan) => plan,
                Err(e) => panic!("{expression}: {e}"),
            };
            let Some(mut prepared) = prepare(&snapshot.model, &snapshot, &plan.anchors[0], None)
            else {
                panic!("the fast path should take {expression}");
            };
            let Some(table) = snapshot.table(plan.anchors[0].table) else {
                panic!("no rows");
            };
            let answer = prepared.run(table, snapshot.epoch, None);
            assert_eq!(answer[0].1[0], expected, "{expression}");
        }
    }

    const SHOP: [(&str, &str); 3] = [
        (
            "tables/orders.yaml",
            "name: orders
mode: append
columns:
  customer: { type: string }
  amount: { type: int64 }
",
        ),
        (
            "tables/customers.yaml",
            "name: customers
mode: upsert
primary_key: [id]
columns:
  id: { type: string }
  region: { type: string, nullable: true }
  age: { type: int64, nullable: true, encoding: plain }
",
        ),
        (
            "model.ossie.yaml",
            r#"version: "0.2.0"
name: shop
datasets:
  - name: orders
    source: orders
  - name: customers
    source: customers
    primary_key: [id]
relationships:
  - name: orders_customer
    from: orders
    to: customers
    from_columns: [customer]
    to_columns: [id]
metrics:
  - name: amount
    expression: { dialects: [{ dialect: OSSIE_SQL_2026, expression: "SUM(orders.amount)" }] }
  - name: buyers
    expression: { dialects: [{ dialect: OSSIE_SQL_2026, expression: "COUNT(DISTINCT orders.customer)" }] }
  - name: ages
    expression: { dialects: [{ dialect: OSSIE_SQL_2026, expression: "SUM(customers.age * orders.amount)" }] }
"#,
        ),
    ];

    /// Write JSON rows and publish.
    fn write(store: &mut Store, model: &Model, table: &str, rows: &str) -> Snapshot {
        let Some(spec) = model.table_named(table) else {
            panic!("no table {table}");
        };
        match json_array(spec, Shape::Rows, rows.as_bytes()) {
            Ok(batch) => store.apply(spec.id, Op::Write, &batch),
            Err(rejected) => panic!("{rejected:?}"),
        };
        store
            .publish()
            .unwrap_or_else(|| panic!("expected an epoch"))
    }

    /// A new customer has no orders yet, so answers over orders are kept;
    /// one that moves, or shows up after its orders, changes them.
    #[test]
    fn a_new_customer_keeps_the_answer() {
        let files = SHOP.map(|(p, t)| (p.to_string(), t.to_string())).to_vec();
        let (set, problems) = ConfigSet::from_files(files);
        assert!(problems.is_empty(), "{problems:?}");
        let model = match compile(&set, &Catalog::default()) {
            (Some(compiled), _) => Arc::new(compiled.model),
            (None, d) => panic!("the shop should compile: {d:?}"),
        };
        let Some(customers) = model.table_named("customers") else {
            panic!("no customers");
        };
        let query = crate::Query {
            metrics: model.metrics.iter().map(|m| m.id).collect(),
            dimensions: vec![crate::Dim {
                field: tidepool_model::ir::FieldRef {
                    table: customers.id,
                    field: "region".to_string(),
                },
                grain: None,
                level: None,
            }],
            ..crate::Query::default()
        };
        let mut store = Store::with_seal_rows(Arc::clone(&model), 4);
        let caches = Caches::new(1 << 20);
        // whether the answer kept (as an engine keeps it) from the last step could be brought up to
        // date, having checked it against one made from nothing
        let mut step = |table: &str, rows: &str| {
            let snapshot = write(&mut store, &model, table, rows);
            let plan = match crate::plan::plan(&model, &query, &|_, s| Ok(s.clone())) {
                Ok(plan) => plan,
                Err(e) => panic!("{e}"),
            };
            let run = |caches: Option<&Caches>, kept: Option<&mut Option<Incremental>>| {
                let Some(mut prepared) = prepare(&model, &snapshot, &plan.anchors[0], caches)
                else {
                    panic!("the fast path should take it");
                };
                let Some(orders) = snapshot.table(plan.anchors[0].table) else {
                    panic!("no orders");
                };
                let fits = kept
                    .as_ref()
                    .and_then(|k| k.as_ref())
                    .is_some_and(|k| prepared.compatible(k, orders));
                let mut answer = prepared.run(orders, snapshot.epoch, kept);
                answer.sort_by(|a, b| a.0[0].sort_cmp(&b.0[0]));
                (fits, answer)
            };
            caches.sweep(snapshot.epoch);
            let mut turn = caches.anchor("orders".into());
            let (fits, answer) = run(Some(&caches), Some(&mut turn.kept));
            drop(turn);
            assert_eq!(answer, run(None, None).1, "after {rows}");
            fits
        };
        step(
            "customers",
            r#"[{"id": "a", "region": "north", "age": 30}, {"id": "b", "region": "south", "age": 40},
                {"id": "c", "region": "north", "age": null}, {"id": "d", "region": null, "age": 50},
                {"id": "e", "region": "east", "age": 60}]"#,
        );
        step(
            "orders",
            r#"[{"customer": "a", "amount": 1}, {"customer": "b", "amount": 2}, {"customer": "z", "amount": 4}]"#,
        );
        assert!(step(
            "customers",
            r#"[{"id": "f", "region": "south", "age": 5}]"#
        ));
        assert!(step(
            "orders",
            r#"[{"customer": "f", "amount": 8}, {"customer": "a", "amount": 16}]"#
        ));
        // `a` moves: its orders do too
        assert!(!step(
            "customers",
            r#"[{"id": "a", "region": "south", "age": 30}]"#
        ));
        // `z` had an order before it was there
        assert!(!step(
            "customers",
            r#"[{"id": "z", "region": "west", "age": 1}]"#
        ));
        // the same row again, and a customer no order has, in a new region
        assert!(step(
            "customers",
            r#"[{"id": "g", "region": "far north", "age": 2}]"#
        ));
        assert!(step("orders", r#"[{"customer": "g", "amount": 32}]"#));
    }

    #[test]
    fn a_morsel_of_nulls_has_no_bounds() {
        assert_eq!(bounds_of(&[0, 0], &[true, true]), Zone::Nulls);
        assert_eq!(
            bounds_of(&[0, 7, -3], &[true, false, false]),
            Zone::Between(-3, 7)
        );
    }
}
