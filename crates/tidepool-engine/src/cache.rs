//! What the engine keeps between queries (plan §6.5).
//!
//! Everything here is keyed by the *identity* of immutable store data: an
//! unchanged table keeps its `Arc<TableSnapshot>` from epoch to epoch, and a
//! segment keeps its `Arc<SegmentData>` until it is sealed into a new one. An
//! entry holds `Weak` references to what it was built from, which both
//! proves it still applies (`ptr_eq`) and keeps the address from being
//! reused while the entry exists. Nothing is invalidated explicitly: an
//! entry whose source is gone is dead, and dead entries are swept.
//!
//! - **Relationship maps**: a related table's values by its key (`Map`),
//!   per path and column. Rebuilt only when a table on the path changes,
//!   or, over a single relationship, brought up to date with the rows that
//!   came and went.
//! - **Join columns**: those values materialized per anchor row, in
//!   morsel-sized chunks filled the first time a scan reads them. Reading a
//!   related field then costs one sequential byte (or two) per row, instead
//!   of a key decode and a random lookup.
//! - **Text hits** (plan §5.7): which rows of a plain string column of one
//!   segment contain a needle, a bitset per morsel filled the first time a
//!   scan reads it. A needle that contains an earlier one searches only the
//!   rows that one found.
//! - **Values** of a field with their rows, as filter lists show them, per
//!   selection: while every table they are computed from is unchanged.
//! - **Morsel bounds**: the min and max of an integer column per morsel of
//!   one segment, noted as a condition reads it, so the next range over a
//!   column that rises with time skips what it can't match.
//! - **Results**, per epoch: a selection toggled back is answered at once.
//! - **Anchor answers**, brought up to date from epoch to epoch by one query
//!   at a time ([`AnchorTurn`]).
//!
//! What can be large has a budget in bytes, and its total is kept as things
//! come and go, so checking it never walks the entries.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError, Weak};

use tidepool_expr::{Expr, Scalar};
use tidepool_model::ir::Model;
use tidepool_store::dict::DictSnapshot;
use tidepool_store::store::{ColumnLayout, DictId, SegmentData, SegmentView, TableSnapshot};

use crate::derived::DerivedDict;
use crate::flight::may_wait;
use crate::lru::Lru;
use crate::text::Needle;
use crate::values::Values;

use crate::fast::{Incremental, MORSEL, Map, Seen};
use crate::query::ResultSet;

/// Codes of one morsel of a join column, as narrow as the map's.
pub(crate) enum Narrow {
    U8(Box<[u8]>),
    U16(Box<[u16]>),
    U32(Box<[u32]>),
}

impl Narrow {
    fn bytes(&self) -> usize {
        match self {
            Self::U8(v) => v.len(),
            Self::U16(v) => v.len() * 2,
            Self::U32(v) => v.len() * 4,
        }
    }
}

/// A related field's codes for every row of one anchor segment, by morsel.
pub(crate) struct JoinColumn {
    chunks: Box<[OnceLock<Narrow>]>,
    /// What every join column holds together.
    held: Arc<AtomicUsize>,
}

impl JoinColumn {
    fn new(rows: usize, held: &Arc<AtomicUsize>) -> Self {
        Self {
            chunks: (0..rows.div_ceil(MORSEL))
                .map(|_| OnceLock::new())
                .collect(),
            held: Arc::clone(held),
        }
    }

    /// The chunk holding rows from `start` (a multiple of [`MORSEL`]),
    /// built by `build` the first time.
    pub(crate) fn chunk(&self, start: usize, build: impl FnOnce() -> Narrow) -> Option<&Narrow> {
        self.chunks.get(start / MORSEL).map(|c| {
            c.get_or_init(|| {
                let chunk = build();
                self.held.fetch_add(chunk.bytes(), Ordering::Relaxed);
                chunk
            })
        })
    }

    fn bytes(&self) -> usize {
        self.chunks
            .iter()
            .filter_map(OnceLock::get)
            .map(Narrow::bytes)
            .sum()
    }
}

impl Drop for JoinColumn {
    fn drop(&mut self) {
        self.held.fetch_sub(self.bytes(), Ordering::Relaxed);
    }
}

/// The rows of one segment's string column containing a needle: a bitset
/// per morsel (bit `r` for the morsel's row `r`), filled on first read.
pub(crate) struct TextHits {
    pub needle: Arc<Needle>,
    chunks: Box<[OnceLock<Box<[u64]>>]>,
    /// Hits of a needle this one contains, when it was cached: in a morsel
    /// it has, only its hits need searching.
    pub wider: Option<Arc<TextHits>>,
    /// What all text hits hold together.
    held: Arc<AtomicUsize>,
}

impl TextHits {
    fn new(
        rows: usize,
        needle: Arc<Needle>,
        wider: Option<Arc<TextHits>>,
        held: &Arc<AtomicUsize>,
    ) -> Self {
        Self {
            needle,
            chunks: (0..rows.div_ceil(MORSEL))
                .map(|_| OnceLock::new())
                .collect(),
            wider,
            held: Arc::clone(held),
        }
    }

    /// The bits of the morsel from `start` (a multiple of [`MORSEL`]),
    /// built by `build` the first time.
    pub(crate) fn chunk(&self, start: usize, build: impl FnOnce() -> Box<[u64]>) -> Option<&[u64]> {
        self.chunks.get(start / MORSEL).map(|c| {
            &**c.get_or_init(|| {
                let bits = build();
                self.held.fetch_add(bits.len() * 8, Ordering::Relaxed);
                bits
            })
        })
    }

    /// The bits of the morsel from `start`, if they were built.
    pub(crate) fn built(&self, start: usize) -> Option<&[u64]> {
        self.chunks
            .get(start / MORSEL)
            .and_then(OnceLock::get)
            .map(|b| &**b)
    }

    fn bytes(&self) -> usize {
        self.chunks
            .iter()
            .filter_map(OnceLock::get)
            .map(|b| b.len() * 8)
            .sum()
    }
}

impl Drop for TextHits {
    fn drop(&mut self) {
        self.held.fetch_sub(self.bytes(), Ordering::Relaxed);
    }
}

/// Smallest and largest non-NULL value of an integer column per morsel of
/// one segment, noted by the first scan that decodes the morsel whole. A
/// morsel of NULLs only is [`Zone::Nulls`].
pub(crate) struct Zones {
    chunks: Box<[OnceLock<Zone>]>,
}

/// What one morsel of an integer column holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Zone {
    Nulls,
    /// Values from the first to the second, both held.
    Between(i64, i64),
}

/// Segments' morsel bounds by (segment, column).
type ZoneEntries = HashMap<(usize, usize), (Weak<SegmentData>, Arc<Zones>)>;

impl Zones {
    fn new(rows: usize) -> Self {
        Self {
            chunks: (0..rows.div_ceil(MORSEL))
                .map(|_| OnceLock::new())
                .collect(),
        }
    }

    /// The bounds of the morsel from `start`, if they were noted.
    pub(crate) fn get(&self, start: usize) -> Option<Zone> {
        self.chunks.get(start / MORSEL)?.get().copied()
    }

    pub(crate) fn note(&self, start: usize, bounds: impl FnOnce() -> Zone) {
        if let Some(chunk) = self.chunks.get(start / MORSEL) {
            chunk.get_or_init(bounds);
        }
    }
}

/// Identifies a relationship map: the tables along the path (by identity),
/// the foreign-key column of each hop, and the target column.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) struct MapKey {
    pub tables: Vec<usize>,
    pub hops: Vec<usize>,
    pub column: usize,
    /// The derived field the values are mapped through, if any.
    pub variant: String,
}

/// The newest map of a path, whatever its tables were then. Those of one
/// hop can grow into the next.
struct Latest {
    /// A model change can rebuild dictionaries, and so change codes.
    model: Weak<Model>,
    map: Arc<Map>,
    seen: Arc<Seen>,
}

/// What stays the same when a related table changes: the table, the
/// foreign-key column, the target column and the derived field.
type LatestKey = (tidepool_model::ir::TableId, Vec<usize>, usize, String);

struct MapEntry {
    tables: Vec<Weak<TableSnapshot>>,
    map: Arc<Map>,
}

struct HierarchyEntry {
    table: Weak<TableSnapshot>,
    columns: tidepool_model::ir::Hierarchy,
    tree: Arc<crate::hierarchy::Hierarchy>,
}

struct JoinEntry {
    segment: Weak<SegmentData>,
    map: Weak<Map>,
    column: Arc<JoinColumn>,
}

/// A text hits entry's key: (segment, column, folded needle).
type TextKey = (usize, usize, Vec<u8>);

struct TextEntry {
    segment: Weak<SegmentData>,
    hits: Arc<TextHits>,
    tick: u64,
}

struct ValuesEntry {
    model: Weak<Model>,
    tables: Vec<Weak<TableSnapshot>>,
    values: Arc<Values>,
}

impl ValuesEntry {
    /// Whether everything they were computed from is still there.
    fn live(&self) -> bool {
        self.model.strong_count() > 0 && self.tables.iter().all(|t| t.strong_count() > 0)
    }
}

#[derive(Default)]
struct Inner {
    /// Fields' values, by (field, selection).
    values: Lru<ValuesEntry>,
    /// Text hits by (segment, column, folded needle).
    texts: HashMap<TextKey, TextEntry>,
    maps: HashMap<MapKey, MapEntry>,
    /// Maps to bring up to date when their table has changed.
    latest: HashMap<LatestKey, Latest>,
    joins: HashMap<(usize, usize), JoinEntry>,
    /// Morsel bounds by (segment, column).
    zones: ZoneEntries,
    /// Hierarchies' trees, by their table's identity.
    hierarchies: HashMap<usize, HierarchyEntry>,
    /// The general path's key indexes, by their table's identity.
    key_indexes: HashMap<usize, (Weak<TableSnapshot>, Arc<crate::exec::KeyIndex>)>,
    /// Derived dictionaries per (base dictionary, expression). Codes never
    /// change, so an entry stays valid; it is extended as its base grows.
    /// Keyed by the dictionary's generation too: a model change can build
    /// a new dictionary under an old id.
    derived: HashMap<(DictId, u32, String), Arc<DerivedDict>>,
    /// Anchor answers kept to be brought up to date, by plan.
    anchors: Lru<Incremental>,
    /// The plans whose answers are being brought up to date.
    busy: HashSet<String>,
    /// `rows` answers kept to be brought up to date, by plan, with the tick
    /// they were last used at.
    rows: HashMap<String, (u64, crate::rows::Kept)>,
    tick: u64,
    /// Answers by query; only the newest epoch's.
    results: (u64, Lru<Arc<ResultSet>>),
    /// The epoch entries were last swept at.
    swept: Option<u64>,
    /// Messages along relationships for selections flowing both ways
    /// (`assoc`), by (relationship, selection); only the newest epoch's.
    messages: (u64, HashMap<String, Arc<crate::query::ValueSet>>),
}

/// The engine's caches. Shared by every query; cheap to look up once per
/// query, never touched per row.
pub(crate) struct Caches {
    inner: Mutex<Inner>,
    /// Join columns are dropped (all of them, for now) past this many bytes.
    join_budget: usize,
    /// Bytes held by join columns and by text hits, those dropped from here
    /// but still being read included.
    join_held: Arc<AtomicUsize>,
    text_held: Arc<AtomicUsize>,
    /// Told when a plan's answer is no longer `busy`.
    freed: Condvar,
}

/// The turn to bring one anchor plan's answer up to date. `kept` is what
/// there was, and what's in it when this is dropped is kept.
///
/// One at a time per plan: a query asking for the same plan meanwhile would
/// find nothing kept, and scan the whole table.
pub(crate) struct AnchorTurn<'a> {
    caches: &'a Caches,
    key: String,
    pub kept: Option<Incremental>,
    /// Whether others wait for this one (or this one couldn't wait).
    holds: bool,
}

impl Drop for AnchorTurn<'_> {
    fn drop(&mut self) {
        // half brought up to date by a panic, it's worth nothing
        let kept = self.kept.take().filter(|_| !std::thread::panicking());
        let kept = kept.map(|k| (k.bytes(), k));
        let mut inner = self.caches.lock();
        if self.holds {
            inner.busy.remove(&self.key);
        }
        // a newer one kept meanwhile wins
        if let Some((bytes, kept)) = kept
            && inner
                .anchors
                .get(&self.key)
                .is_none_or(|k| k.epoch() <= kept.epoch())
        {
            let key = std::mem::take(&mut self.key);
            inner.anchors.put(key, kept, bytes, self.caches.join_budget);
        }
        drop(inner);
        self.caches.freed.notify_all();
    }
}

/// `rows` answers kept to be brought up to date, at most.
const ROWS: usize = 256;

/// Bytes of an epoch's results kept, at most.
const RESULT_BYTES: usize = 64 << 20;

/// Bytes of text hits kept, at most: 64 MB is a search over 512M rows.
const TEXT_BYTES: usize = 64 << 20;

/// Bytes of fields' values kept, at most.
const VALUES_BYTES: usize = 64 << 20;

/// Bytes of a value's text, which it holds outside itself.
fn text_of(value: &Scalar) -> usize {
    match value {
        Scalar::String(text) => text.capacity(),
        _ => 0,
    }
}

fn address<T: ?Sized>(arc: &Arc<T>) -> usize {
    Arc::as_ptr(arc).cast::<()>() as usize
}

impl Caches {
    pub(crate) fn new(join_budget: usize) -> Self {
        Self {
            inner: Mutex::new(Inner::default()),
            join_budget,
            join_held: Arc::default(),
            text_held: Arc::default(),
            freed: Condvar::new(),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        // a panic while holding the lock leaves nothing half-written that
        // matters: entries are inserted whole
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The map for `tables` (every table on the path, anchor excluded),
    /// built by `build` unless a live one is cached.
    /// When only the table's rows changed since the last one was, `grow` is
    /// asked to bring that one up to date first.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn map(
        &self,
        model: &Arc<Model>,
        tables: &[&Arc<TableSnapshot>],
        hops: Vec<usize>,
        column: usize,
        variant: &str,
        grow: impl FnOnce(&Map, &Seen) -> Option<Map>,
        build: impl FnOnce() -> Option<Map>,
    ) -> Option<Arc<Map>> {
        let key = MapKey {
            tables: tables.iter().map(|t| address(t)).collect(),
            hops,
            column,
            variant: variant.to_string(),
        };
        if let Some(entry) = self.lock().maps.get(&key)
            && entry
                .tables
                .iter()
                .zip(tables)
                .all(|(w, t)| w.upgrade().is_some_and(|w| Arc::ptr_eq(&w, t)))
        {
            return Some(Arc::clone(&entry.map));
        }
        // built outside the lock: other queries go on meanwhile
        let [table, ..] = tables else { return None };
        let latest = (table.id, key.hops.clone(), column, key.variant.clone());
        let known = self
            .lock()
            .latest
            .get(&latest)
            .filter(|l| l.model.upgrade().is_some_and(|m| Arc::ptr_eq(&m, model)))
            .map(|l| (Arc::clone(&l.map), Arc::clone(&l.seen)));
        let grown = known.and_then(|(map, seen)| grow(&map, &seen));
        let map = Arc::new(match grown {
            Some(map) => map,
            None => build()?,
        });
        let mut inner = self.lock();
        inner.latest.insert(
            latest,
            Latest {
                model: Arc::downgrade(model),
                map: Arc::clone(&map),
                seen: Arc::new(Seen::new(table)),
            },
        );
        inner.maps.insert(
            key,
            MapEntry {
                tables: tables.iter().map(|t| Arc::downgrade(t)).collect(),
                map: Arc::clone(&map),
            },
        );
        Some(map)
    }

    /// The tree of a hierarchy over `table`, built by `build` unless the
    /// table is unchanged since it last was.
    pub(crate) fn hierarchy(
        &self,
        table: &Arc<TableSnapshot>,
        columns: &tidepool_model::ir::Hierarchy,
        build: impl FnOnce() -> Option<crate::hierarchy::Hierarchy>,
    ) -> Option<Arc<crate::hierarchy::Hierarchy>> {
        if let Some(entry) = self.lock().hierarchies.get(&address(table))
            && entry.columns == *columns
            && entry
                .table
                .upgrade()
                .is_some_and(|t| Arc::ptr_eq(&t, table))
        {
            return Some(Arc::clone(&entry.tree));
        }
        let tree = Arc::new(build()?);
        self.lock().hierarchies.insert(
            address(table),
            HierarchyEntry {
                table: Arc::downgrade(table),
                columns: *columns,
                tree: Arc::clone(&tree),
            },
        );
        Some(tree)
    }

    /// The key index of `table`, built by `build` unless the table is
    /// unchanged since it last was.
    pub(crate) fn key_index(
        &self,
        table: &Arc<TableSnapshot>,
        build: impl FnOnce() -> crate::exec::KeyIndex,
    ) -> Arc<crate::exec::KeyIndex> {
        if let Some((known, index)) = self.lock().key_indexes.get(&address(table))
            && known.upgrade().is_some_and(|t| Arc::ptr_eq(&t, table))
        {
            return Arc::clone(index);
        }
        let index = Arc::new(build());
        self.lock()
            .key_indexes
            .insert(address(table), (Arc::downgrade(table), Arc::clone(&index)));
        index
    }

    /// The derived dictionary of `expr` over `dict`, covering every code.
    pub(crate) fn derived(
        &self,
        id: DictId,
        expr: &Expr,
        slot: u32,
        layout: &ColumnLayout,
        dict: &DictSnapshot,
    ) -> Arc<DerivedDict> {
        let key = (id, dict.generation(), format!("{expr:?}"));
        let known = self.lock().derived.get(&key).cloned();
        if let Some(known) = &known
            && known.covers(dict)
        {
            return Arc::clone(known);
        }
        // extended outside the lock; the newest one wins
        let next = Arc::new(match known {
            Some(known) => known.extend(expr, slot, layout, dict),
            None => DerivedDict::empty().extend(expr, slot, layout, dict),
        });
        let mut inner = self.lock();
        let keep = inner
            .derived
            .get(&key)
            .is_none_or(|k| k.map.len() < next.map.len());
        if keep {
            inner.derived.insert(key, Arc::clone(&next));
        }
        next
    }

    /// The join column of `segment` through `map`, empty until scanned.
    pub(crate) fn join(&self, segment: &Arc<SegmentData>, map: &Arc<Map>) -> Arc<JoinColumn> {
        let key = (address(segment), address(map));
        let mut inner = self.lock();
        if let Some(entry) = inner.joins.get(&key)
            && entry
                .segment
                .upgrade()
                .is_some_and(|s| Arc::ptr_eq(&s, segment))
            && entry.map.upgrade().is_some_and(|m| Arc::ptr_eq(&m, map))
        {
            return Arc::clone(&entry.column);
        }
        let column = Arc::new(JoinColumn::new(segment.rows as usize, &self.join_held));
        inner.joins.insert(
            key,
            JoinEntry {
                segment: Arc::downgrade(segment),
                map: Arc::downgrade(map),
                column: Arc::clone(&column),
            },
        );
        column
    }

    /// The morsel bounds of integer column `column`, per segment; empty
    /// until scanned.
    pub(crate) fn zones(&self, segments: &[SegmentView], column: usize) -> Vec<Arc<Zones>> {
        let mut inner = self.lock();
        segments
            .iter()
            .map(|view| {
                let key = (address(&view.data), column);
                if let Some((segment, zones)) = inner.zones.get(&key)
                    && segment
                        .upgrade()
                        .is_some_and(|s| Arc::ptr_eq(&s, &view.data))
                {
                    return Arc::clone(zones);
                }
                let zones = Arc::new(Zones::new(view.data.rows as usize));
                inner
                    .zones
                    .insert(key, (Arc::downgrade(&view.data), Arc::clone(&zones)));
                zones
            })
            .collect()
    }

    /// The hits of `needle` in column `column` of `segment`, empty until
    /// scanned; with the hits of the longest cached needle it contains.
    pub(crate) fn text(
        &self,
        segment: &Arc<SegmentData>,
        column: usize,
        needle: &Arc<Needle>,
    ) -> Arc<TextHits> {
        let at = address(segment);
        let key = (at, column, needle.folded().to_vec());
        let mut inner = self.lock();
        inner.tick += 1;
        let tick = inner.tick;
        if let Some(entry) = inner.texts.get_mut(&key)
            && entry
                .segment
                .upgrade()
                .is_some_and(|s| Arc::ptr_eq(&s, segment))
        {
            entry.tick = tick;
            return Arc::clone(&entry.hits);
        }
        let wider = inner
            .texts
            .iter()
            .filter(|((s, c, _), e)| {
                *s == at
                    && *c == column
                    && e.segment
                        .upgrade()
                        .is_some_and(|s| Arc::ptr_eq(&s, segment))
                    && needle.narrows(&e.hits.needle)
            })
            .max_by_key(|(_, e)| e.hits.needle.folded().len())
            .map(|(_, e)| Arc::clone(&e.hits));
        let hits = Arc::new(TextHits::new(
            segment.rows as usize,
            Arc::clone(needle),
            wider,
            &self.text_held,
        ));
        inner.texts.insert(
            key,
            TextEntry {
                segment: Arc::downgrade(segment),
                hits: Arc::clone(&hits),
                tick,
            },
        );
        hits
    }

    /// The values kept under `key` (a field and a selection), if they were
    /// computed from `model` and these very `tables`.
    pub(crate) fn values(
        &self,
        key: &str,
        model: &Arc<Model>,
        tables: &[&Arc<TableSnapshot>],
    ) -> Option<Arc<Values>> {
        let mut inner = self.lock();
        let entry = inner.values.get(key)?;
        let same = entry
            .model
            .upgrade()
            .is_some_and(|m| Arc::ptr_eq(&m, model))
            && entry.tables.len() == tables.len()
            && entry
                .tables
                .iter()
                .zip(tables)
                .all(|(w, t)| w.upgrade().is_some_and(|w| Arc::ptr_eq(&w, t)));
        same.then(|| Arc::clone(&entry.values))
    }

    pub(crate) fn keep_values(
        &self,
        key: &str,
        model: &Arc<Model>,
        tables: &[&Arc<TableSnapshot>],
        values: &Arc<Values>,
    ) {
        let text: usize = values.iter().map(|(v, _)| text_of(v)).sum();
        let bytes = text + values.capacity() * size_of::<(Scalar, i64)>();
        let entry = ValuesEntry {
            model: Arc::downgrade(model),
            tables: tables.iter().map(|t| Arc::downgrade(t)).collect(),
            values: Arc::clone(values),
        };
        let mut inner = self.lock();
        inner.values.retain(ValuesEntry::live);
        inner
            .values
            .put(key.to_string(), entry, bytes, VALUES_BYTES);
    }

    /// Drop entries whose sources are gone, and join columns and text hits
    /// past their budgets. Sources go when an epoch replaces them, so once
    /// per epoch is enough while the budgets hold.
    pub(crate) fn sweep(&self, epoch: u64) {
        let held = |bytes: &AtomicUsize| bytes.load(Ordering::Relaxed);
        let mut inner = self.lock();
        if inner.swept == Some(epoch)
            && held(&self.join_held) <= self.join_budget
            && held(&self.text_held) <= TEXT_BYTES
        {
            return;
        }
        inner.swept = Some(epoch);
        inner
            .maps
            .retain(|_, e| e.tables.iter().all(|t| t.strong_count() > 0));
        inner
            .joins
            .retain(|_, e| e.segment.strong_count() > 0 && e.map.strong_count() > 0);
        inner.zones.retain(|_, (s, _)| s.strong_count() > 0);
        inner.latest.retain(|_, l| l.model.strong_count() > 0);
        inner.hierarchies.retain(|_, e| e.table.strong_count() > 0);
        inner.key_indexes.retain(|_, (t, _)| t.strong_count() > 0);
        inner.values.retain(ValuesEntry::live);
        // an answer is brought up to date from the map in use or the last
        // one before it; with an older one it would only keep that alive
        let maps: HashSet<usize> = inner
            .maps
            .values()
            .map(|e| address(&e.map))
            .chain(inner.latest.values().map(|l| address(&l.map)))
            .collect();
        inner
            .anchors
            .retain(|kept| kept.maps().all(|map| maps.contains(&address(map))));
        inner.texts.retain(|_, e| e.segment.strong_count() > 0);
        // the least recently used hits past their budget (a narrower
        // needle's `wider` keeps what it uses alive meanwhile)
        let mut text = held(&self.text_held);
        if text > TEXT_BYTES {
            let mut ticks: Vec<(u64, TextKey)> = inner
                .texts
                .iter()
                .map(|(k, e)| (e.tick, k.clone()))
                .collect();
            ticks.sort_unstable();
            for (_, key) in ticks {
                if text <= TEXT_BYTES {
                    break;
                }
                if let Some(entry) = inner.texts.remove(&key) {
                    text = text.saturating_sub(entry.hits.bytes());
                }
            }
        }
        if held(&self.join_held) > self.join_budget {
            inner.joins.clear();
        }
    }

    pub(crate) fn result(&self, epoch: u64, query: &str) -> Option<Arc<ResultSet>> {
        let mut inner = self.lock();
        let (of, results) = &mut inner.results;
        (*of == epoch)
            .then(|| results.get(query).map(Arc::clone))
            .flatten()
    }

    pub(crate) fn keep_result(&self, epoch: u64, query: &str, result: &Arc<ResultSet>) {
        let bytes = result
            .rows
            .iter()
            .map(|row| {
                size_of::<Vec<Scalar>>()
                    + row.capacity() * size_of::<Scalar>()
                    + row.iter().map(text_of).sum::<usize>()
            })
            .sum();
        let mut inner = self.lock();
        let (of, results) = &mut inner.results;
        if *of > epoch {
            return;
        }
        // a newer epoch makes every older answer stale
        if *of < epoch {
            (*of, *results) = (epoch, Lru::default());
        }
        results.put(query.to_string(), Arc::clone(result), bytes, RESULT_BYTES);
    }

    /// The turn to bring the anchor plan `key`'s answer up to date, once
    /// whoever has it is done. Nothing is waited for while holding one, so
    /// turns can't wait for each other.
    pub(crate) fn anchor(&self, key: String) -> AnchorTurn<'_> {
        let mut inner = self.lock();
        while inner.busy.contains(&key) && may_wait() {
            inner = self
                .freed
                .wait(inner)
                .unwrap_or_else(PoisonError::into_inner);
        }
        let holds = inner.busy.insert(key.clone());
        let kept = inner.anchors.remove(&key);
        AnchorTurn {
            caches: self,
            key,
            kept,
            holds,
        }
    }

    /// The kept answer of a `rows` query, taken out while it's brought up
    /// to date.
    pub(crate) fn take_rows(&self, key: &str) -> Option<crate::rows::Kept> {
        self.lock().rows.remove(key).map(|(_, kept)| kept)
    }

    /// Keep a `rows` answer; the least recently used go past [`ROWS`].
    pub(crate) fn keep_rows(&self, key: String, kept: crate::rows::Kept) {
        let mut inner = self.lock();
        inner.tick += 1;
        let tick = inner.tick;
        if inner
            .rows
            .get(&key)
            .is_some_and(|(_, k)| k.epoch() > kept.epoch())
        {
            return;
        }
        inner.rows.insert(key, (tick, kept));
        if inner.rows.len() > ROWS
            && let Some(oldest) = inner
                .rows
                .iter()
                .min_by_key(|(_, (t, _))| *t)
                .map(|(k, _)| k.clone())
        {
            inner.rows.remove(&oldest);
        }
    }

    /// A message computed earlier in `epoch`.
    pub(crate) fn message(&self, epoch: u64, key: &str) -> Option<Arc<crate::query::ValueSet>> {
        let inner = self.lock();
        (inner.messages.0 == epoch)
            .then(|| inner.messages.1.get(key).cloned())
            .flatten()
    }

    /// Keep a message for the rest of `epoch`.
    pub(crate) fn keep_message(&self, epoch: u64, key: String, set: Arc<crate::query::ValueSet>) {
        let mut inner = self.lock();
        if inner.messages.0 != epoch {
            inner.messages = (epoch, HashMap::new());
        }
        inner.messages.1.insert(key, set);
    }

    /// Bytes held by join columns, text hits, kept answers, results and
    /// fields' values.
    pub(crate) fn bytes(&self) -> usize {
        let inner = self.lock();
        self.join_bytes()
            + self.text_held.load(Ordering::Relaxed)
            + inner.anchors.bytes()
            + inner.results.1.bytes()
            + inner.values.bytes()
    }

    /// Bytes held by join columns, for status pages and tests.
    pub(crate) fn join_bytes(&self) -> usize {
        self.join_held.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use super::*;

    #[test]
    fn an_anchors_answer_is_brought_up_to_date_by_one_at_a_time() {
        for panics in [false, true] {
            let caches = &Caches::new(1 << 20);
            std::thread::scope(|scope| {
                let turn = caches.anchor("a".into());
                // another plan's isn't held up
                drop(caches.anchor("b".into()));
                let (got, waiting) = mpsc::channel();
                scope.spawn(move || {
                    let turn = caches.anchor("a".into());
                    let _ = got.send(turn.holds);
                });
                assert!(
                    waiting.recv_timeout(Duration::from_millis(50)).is_err(),
                    "it should wait"
                );
                // one of the pool's threads never does
                assert!(!rayon::scope(|_| caches.anchor("a".into()).holds));
                let _ = scope
                    .spawn(move || {
                        let _turn = turn;
                        assert!(!panics, "planted: the scan fails");
                    })
                    .join();
                assert_eq!(waiting.recv_timeout(Duration::from_secs(20)), Ok(true));
            });
            assert!(caches.lock().busy.is_empty());
        }
    }

    #[test]
    fn join_columns_are_counted_as_they_fill_and_go() {
        let held = Arc::default();
        let column = JoinColumn::new(2 * MORSEL, &held);
        assert_eq!(held.load(Ordering::Relaxed), 0);
        for _ in 0..2 {
            let chunk = column.chunk(MORSEL, || Narrow::U16(vec![0; MORSEL].into()));
            assert!(chunk.is_some());
            assert_eq!(held.load(Ordering::Relaxed), 2 * MORSEL, "counted once");
        }
        drop(column);
        assert_eq!(held.load(Ordering::Relaxed), 0);
    }
}
