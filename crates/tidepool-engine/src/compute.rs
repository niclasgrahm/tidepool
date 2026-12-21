//! Arithmetic a morsel at a time, for computed aggregate arguments such as
//! `SUM(quantity * amount)`.
//!
//! The answers are those of [`tidepool_expr::eval::eval`], value for value:
//! integers and decimals are computed exactly (as `i128`, a decimal as its
//! scaled integer), an overflow is NULL, and so is dividing by zero.
//! [`Compute::new`] returns `None` for anything but arithmetic over numbers,
//! which leaves the general path to do it.

use tidepool_expr::scalar::{Arith, pow10};
use tidepool_expr::{Expr, Scalar, Type};

use crate::fast::Values;

/// An arithmetic expression over a plan's reads, and its type.
pub(crate) struct Compute {
    node: Node,
    pub ty: Type,
}

enum Node {
    /// A read's stored numbers.
    Read(usize),
    /// A dictionary-coded read's numbers, by code.
    Coded(usize, Column),
    Literal(Scalar),
    Neg(Box<Compute>),
    Arith(Arith, Box<Compute>, Box<Compute>),
}

/// What a leaf can be read as.
pub(crate) enum Leaf {
    Stored(Type),
    /// The value of every code.
    Coded(Type, Vec<Scalar>),
}

/// Computed values and which of them are NULL.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Column {
    /// Integers and decimals (scaled).
    Exact(Vec<i128>, Vec<bool>),
    Floats(Vec<f64>, Vec<bool>),
}

fn scale(ty: Type) -> u8 {
    match ty {
        Type::Decimal(scale) => scale,
        _ => 0,
    }
}

impl Compute {
    /// `expr` over the reads `leaf` describes, if it's all arithmetic.
    pub(crate) fn new(expr: &Expr, leaf: &dyn Fn(usize) -> Option<Leaf>) -> Option<Self> {
        let number = |ty: Type| matches!(ty, Type::Int | Type::Float | Type::Decimal(_));
        let this = match expr {
            Expr::Column { slot, .. } => {
                let read = *slot as usize;
                match leaf(read)? {
                    Leaf::Stored(ty) => Self {
                        node: Node::Read(read),
                        ty,
                    },
                    Leaf::Coded(ty, values) => Self {
                        node: Node::Coded(read, column(ty, &values)?),
                        ty,
                    },
                }
            }
            Expr::Literal(value, _) => Self {
                ty: match value {
                    Scalar::Int(_) => Type::Int,
                    Scalar::Float(_) => Type::Float,
                    Scalar::Decimal(_, scale) => Type::Decimal(*scale),
                    _ => return None,
                },
                node: Node::Literal(value.clone()),
            },
            Expr::Neg(arg, _) => {
                let arg = Self::new(arg, leaf)?;
                Self {
                    ty: arg.ty,
                    node: Node::Neg(Box::new(arg)),
                }
            }
            Expr::Arith {
                op,
                left,
                right,
                ty,
            } => {
                let (left, right) = (Self::new(left, leaf)?, Self::new(right, leaf)?);
                // the type says how the values are scaled: it must be what
                // these operands give
                if tidepool_expr::scalar::arith_type(*op, left.ty, right.ty) != Some(*ty) {
                    return None;
                }
                Self {
                    node: Node::Arith(*op, Box::new(left), Box::new(right)),
                    ty: *ty,
                }
            }
            _ => return None,
        };
        // `pow10` holds up to 10^38
        (number(this.ty) && scale(this.ty) <= 38).then_some(this)
    }

    /// The value for each of `rows` of `values` (the plan's reads).
    pub(crate) fn eval(&self, values: &[Values], rows: &[u32]) -> Column {
        let at = rows.iter().map(|r| *r as usize);
        match &self.node {
            Node::Read(read) => match &values[*read] {
                Values::Ints(v, n) => Column::Exact(
                    at.clone().map(|r| i128::from(v[r])).collect(),
                    at.map(|r| n[r]).collect(),
                ),
                Values::Floats(v, n) => Column::Floats(
                    at.clone().map(|r| v[r]).collect(),
                    at.map(|r| n[r]).collect(),
                ),
                // `new` was told what is stored
                Values::Codes(_) => Column::Exact(vec![0; rows.len()], vec![true; rows.len()]),
            },
            Node::Coded(read, by_code) => {
                let Values::Codes(codes) = &values[*read] else {
                    return Column::Exact(vec![0; rows.len()], vec![true; rows.len()]);
                };
                let code = at.map(|r| codes[r] as usize);
                match by_code {
                    Column::Exact(v, n) => Column::Exact(
                        code.clone()
                            .map(|c| v.get(c).copied().unwrap_or(0))
                            .collect(),
                        code.map(|c| n.get(c).copied().unwrap_or(true)).collect(),
                    ),
                    Column::Floats(v, n) => Column::Floats(
                        code.clone()
                            .map(|c| v.get(c).copied().unwrap_or(0.0))
                            .collect(),
                        code.map(|c| n.get(c).copied().unwrap_or(true)).collect(),
                    ),
                }
            }
            Node::Literal(value) => match value {
                Scalar::Float(v) => Column::Floats(vec![*v; rows.len()], vec![false; rows.len()]),
                _ => Column::Exact(
                    vec![value.as_decimal(scale(self.ty)).unwrap_or(0); rows.len()],
                    vec![false; rows.len()],
                ),
            },
            Node::Neg(arg) => match arg.eval(values, rows) {
                Column::Exact(mut v, mut n) => {
                    let int = self.ty == Type::Int;
                    for (v, n) in v.iter_mut().zip(&mut n) {
                        *v = -*v;
                        *n |= int && i64::try_from(*v).is_err();
                    }
                    Column::Exact(v, n)
                }
                Column::Floats(mut v, n) => {
                    for v in &mut v {
                        *v = -*v;
                    }
                    Column::Floats(v, n)
                }
            },
            Node::Arith(op, left, right) => {
                let (a, b) = (left.eval(values, rows), right.eval(values, rows));
                if self.ty == Type::Float {
                    floats(*op, a.into_floats(left.ty), b.into_floats(right.ty))
                } else {
                    exact(*op, self.ty, (a, left.ty), (b, right.ty))
                }
            }
        }
    }
}

/// `values` as a column of `ty`; `None` if one isn't of that type.
fn column(ty: Type, values: &[Scalar]) -> Option<Column> {
    let nulls = values.iter().map(Scalar::is_null).collect();
    Some(match ty {
        Type::Float => Column::Floats(
            values
                .iter()
                .map(|v| match v {
                    Scalar::Null => Some(0.0),
                    Scalar::Float(f) => Some(*f),
                    _ => None,
                })
                .collect::<Option<_>>()?,
            nulls,
        ),
        Type::Int | Type::Decimal(_) => Column::Exact(
            values
                .iter()
                .map(|v| match (v, ty) {
                    (Scalar::Null, _) => Some(0),
                    (Scalar::Int(v), Type::Int) => Some(i128::from(*v)),
                    (Scalar::Decimal(v, s), Type::Decimal(scale)) if *s == scale => Some(*v),
                    _ => None,
                })
                .collect::<Option<_>>()?,
            nulls,
        ),
        _ => return None,
    })
}

impl Column {
    /// As floats, as [`Scalar::as_f64`] converts a value of `ty`.
    #[allow(clippy::cast_precision_loss)]
    fn into_floats(self, ty: Type) -> (Vec<f64>, Vec<bool>) {
        match self {
            Self::Floats(v, n) => (v, n),
            Self::Exact(v, n) => {
                let by = 10f64.powi(i32::from(scale(ty)));
                (v.into_iter().map(|v| v as f64 / by).collect(), n)
            }
        }
    }
}

fn floats(
    op: Arith,
    (mut a, mut n): (Vec<f64>, Vec<bool>),
    (b, m): (Vec<f64>, Vec<bool>),
) -> Column {
    let each = |a: &mut [f64], f: fn(f64, f64) -> f64| {
        a.iter_mut().zip(&b).for_each(|(a, b)| *a = f(*a, *b));
    };
    match op {
        Arith::Add => each(&mut a, |a, b| a + b),
        Arith::Sub => each(&mut a, |a, b| a - b),
        Arith::Mul => each(&mut a, |a, b| a * b),
        Arith::Div => each(&mut a, |a, b| a / b),
        Arith::Mod => each(&mut a, |a, b| a % b),
    }
    let divides = matches!(op, Arith::Div | Arith::Mod);
    for ((n, m), b) in n.iter_mut().zip(m).zip(&b) {
        *n = *n || m || (divides && *b == 0.0);
    }
    Column::Floats(a, n)
}

/// A product, `None` past `i128`. Most factors are 64-bit, whose product
/// always fits: that skips a slow check.
#[inline]
fn product(a: i128, b: i128) -> Option<i128> {
    match (i64::try_from(a), i64::try_from(b)) {
        (Ok(a), Ok(b)) => Some(i128::from(a) * i128::from(b)),
        _ => a.checked_mul(b),
    }
}

fn exact(op: Arith, ty: Type, (a, left): (Column, Type), (b, right): (Column, Type)) -> Column {
    let (Column::Exact(mut a, mut n), Column::Exact(b, m)) = (a, b) else {
        // `arith_type` makes anything with a float a float
        return Column::Exact(Vec::new(), Vec::new());
    };
    // a product's scale is the operands' together; anything else is done at
    // the result's scale
    let up = |from: Type| match op {
        Arith::Mul => 1,
        _ => pow10(scale(ty).saturating_sub(scale(from))),
    };
    let (up_a, up_b) = (up(left), up(right));
    let int = ty == Type::Int;
    for (((a, n), b), m) in a.iter_mut().zip(&mut n).zip(&b).zip(&m) {
        let value = match op {
            Arith::Mul => product(*a, *b),
            _ => product(*a, up_a)
                .zip(product(*b, up_b))
                .and_then(|(a, b)| match op {
                    Arith::Add => a.checked_add(b),
                    Arith::Sub => a.checked_sub(b),
                    // as 64-bit integers: the smallest one % -1 overflows
                    Arith::Mod if int => i64::try_from(a)
                        .ok()
                        .zip(i64::try_from(b).ok())
                        .and_then(|(a, b)| a.checked_rem(b))
                        .map(i128::from),
                    Arith::Mod => a.checked_rem(b),
                    Arith::Mul | Arith::Div => None,
                }),
        }
        .filter(|v| !int || i64::try_from(*v).is_ok());
        *n |= m | value.is_none();
        *a = value.unwrap_or(0);
    }
    Column::Exact(a, n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tidepool_expr::eval::eval;
    use tidepool_expr::scalar::arith_type;

    /// Every operator over every pairing of types and awkward values gives
    /// what the row-at-a-time evaluator gives.
    #[test]
    fn agrees_with_the_evaluator() {
        // any two columns meet in every pair of their seven values: the rows
        // are (x, y), and the columns read x, y, x + y and 2x + y (mod 7)
        let rows: Vec<u32> = (0..49).rev().collect();
        let pick = |k: usize| (0..49).map(move |r| [r % 7, r / 7, r + r / 7, 2 * r + r / 7][k] % 7);
        let ints = [0, 1, -1, 7, i64::MAX, i64::MIN, 3];
        let doubles = [0.0, 1.5, -2.0, 1e300, -0.0, 3.0, 9.0];
        let nulls = |k: usize| pick(k).map(|v| v == 6).collect::<Vec<bool>>();
        let int = |k: usize| Values::Ints(pick(k).map(|v| ints[v]).collect(), nulls(k));
        let coded: Vec<Scalar> = std::iter::once(Scalar::Null)
            .chain([0, 5, -250, i64::MAX].map(|v| Scalar::Decimal(v.into(), 2)))
            .collect();
        let values = [
            int(0),
            int(1),
            Values::Floats(pick(2).map(|v| doubles[v]).collect(), nulls(2)),
            Values::Codes(pick(3).map(|v| [0, 1, 2, 3, 4, 2, 1][v]).collect()),
        ];
        let types = [Type::Int, Type::Decimal(3), Type::Float, Type::Decimal(2)];
        let leaf = |read: usize| {
            Some(match read {
                3 => Leaf::Coded(types[3], coded.clone()),
                _ => Leaf::Stored(types[read]),
            })
        };
        // row `r` as the evaluator reads it
        let scalar = |read: usize, r: usize| -> Scalar {
            match &values[read] {
                Values::Ints(_, n) | Values::Floats(_, n) if n[r] => Scalar::Null,
                Values::Ints(v, _) if read == 0 => Scalar::Int(v[r]),
                Values::Ints(v, _) => Scalar::Decimal(v[r].into(), 3),
                Values::Floats(v, _) => Scalar::Float(v[r]),
                Values::Codes(c) => coded[c[r] as usize].clone(),
            }
        };
        let column = |slot: usize| Expr::Column {
            slot: u32::try_from(slot).unwrap_or(0),
            ty: types[slot],
        };
        let arith = |op, left: Expr, right: Expr| Expr::Arith {
            op,
            ty: arith_type(op, left.ty(), right.ty()).unwrap_or(Type::Null),
            left: Box::new(left),
            right: Box::new(right),
        };
        let mut checked = 0;
        for op in [Arith::Add, Arith::Sub, Arith::Mul, Arith::Div, Arith::Mod] {
            for (a, ty) in types.iter().enumerate() {
                for b in 0..4 {
                    // (a op b) * 3 - (-a)
                    let expr = arith(
                        Arith::Sub,
                        arith(
                            Arith::Mul,
                            arith(op, column(a), column(b)),
                            Expr::Literal(Scalar::Int(3), Type::Int),
                        ),
                        Expr::Neg(Box::new(column(a)), *ty),
                    );
                    let Some(compute) = Compute::new(&expr, &leaf) else {
                        panic!("{expr:?} is arithmetic");
                    };
                    let got = compute.eval(&values, &rows);
                    for (i, r) in rows.iter().enumerate() {
                        let row: Vec<Scalar> =
                            (0..4).map(|read| scalar(read, *r as usize)).collect();
                        let got = match &got {
                            Column::Exact(_, n) | Column::Floats(_, n) if n[i] => Scalar::Null,
                            Column::Exact(v, _) => match compute.ty {
                                Type::Int => Scalar::Int(i64::try_from(v[i]).unwrap_or(0)),
                                ty => Scalar::Decimal(v[i], scale(ty)),
                            },
                            Column::Floats(v, _) => Scalar::Float(v[i]),
                        };
                        // by text: NaN (infinity less itself) is itself
                        assert_eq!(
                            format!("{got:?}"),
                            format!("{:?}", eval(&expr, &row)),
                            "{op} of {a} and {b}, {row:?}"
                        );
                        checked += 1;
                    }
                }
            }
        }
        assert_eq!(checked, 5 * 16 * 49);
    }

    #[test]
    fn anything_else_is_left_to_the_general_path() {
        let leaf = |_: usize| Some(Leaf::Stored(Type::Int));
        let column = Expr::Column {
            slot: 0,
            ty: Type::Int,
        };
        let other = Expr::Coalesce(vec![column.clone()], Type::Int);
        assert!(Compute::new(&other, &leaf).is_none());
        assert!(Compute::new(&Expr::Literal(Scalar::Null, Type::Null), &leaf).is_none());
        assert!(Compute::new(&column, &|_| None).is_none());
        assert!(Compute::new(&column, &leaf).is_some());
    }
}
