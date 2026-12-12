//! Bounded array expressions. Results feed other functions and array formulas.
use super::super::eval::{Array, Eval, Evaluator};
use super::{arity, array_arg, Expr};
use crate::value::{compare_text, round15, CellError, Value};
use std::cmp::Ordering;

pub(super) fn call(ev: &mut Evaluator, name: &str, args: &[Expr]) -> Option<Eval> {
    let (min, max) = match name {
        "SEQUENCE" | "SORT" => (1, 4),
        "UNIQUE" | "TOCOL" | "TOROW" => (1, 3),
        "FILTER" | "TAKE" | "DROP" => (2, 3),
        "CHOOSECOLS" | "CHOOSEROWS" | "SORTBY" => (2, 255),
        "VSTACK" | "HSTACK" => (1, 254),
        _ => return None,
    };
    if let Some(error) = arity(args, min, max) {
        return Some(error);
    }
    Some(run(ev, name, args).unwrap_or_else(Eval::error))
}

pub(super) fn reserve(ev: &mut Evaluator, rows: usize, cols: usize) -> Result<usize, CellError> {
    if rows == 0 || cols == 0 {
        return Err(CellError::Calc);
    }
    if rows > crate::refs::MAX_ROWS as usize || cols > crate::refs::MAX_COLS as usize {
        return Err(CellError::Num);
    }
    let n = rows.checked_mul(cols).ok_or(CellError::Num)?;
    ev.array_budget = ev.array_budget.checked_sub(n).ok_or(CellError::Num)?;
    Ok(n)
}

// A total order is necessary for sort. Blanks sort last and stay
// distinct from empty strings, zero and FALSE when finding unique rows.
fn order(a: &Value, b: &Value) -> Ordering {
    let rank = |v: &Value| match v {
        Value::Number(_) => 0,
        Value::Text(_) => 1,
        Value::Bool(_) => 2,
        Value::Error(_) => 3,
        Value::Empty => 4,
    };
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => round15(*x)
            .partial_cmp(&round15(*y))
            .unwrap_or(Ordering::Equal),
        (Value::Text(x), Value::Text(y)) => compare_text(x, y),
        (Value::Bool(x), Value::Bool(y)) => x.cmp(y),
        (Value::Error(x), Value::Error(y)) => x.as_str().cmp(y.as_str()),
        _ => rank(a).cmp(&rank(b)),
    }
}

fn run(ev: &mut Evaluator, name: &str, args: &[Expr]) -> Result<Eval, CellError> {
    if name == "SEQUENCE" {
        let rows = ev.number_or(args, 0, 1.)?;
        let cols = ev.number_or(args, 1, 1.)?;
        if rows < 0. || cols < 0. {
            return Err(CellError::Value);
        }
        let (rows, cols) = (rows as usize, cols as usize);
        let start = ev.number_or(args, 2, 1.)?;
        let step = ev.number_or(args, 3, 1.)?;
        let count = reserve(ev, rows, cols)?;
        let mut data = Vec::with_capacity(count);
        for i in 0..count {
            if i % 1024 == 0 && ev.grid.interrupted() {
                return Err(CellError::Calc);
            }
            let value = start + step * i as f64;
            if !value.is_finite() {
                return Err(CellError::Num);
            }
            data.push(Value::Number(value));
        }
        return Ok(Eval::Array(Array::new(rows, cols, data)));
    }
    if matches!(name, "HSTACK" | "VSTACK") {
        return stack(ev, args, name == "HSTACK");
    }
    let a = array_arg(ev, args, 0);
    if a.data.len() > 250_000 {
        return Err(CellError::Num);
    }
    if matches!(name, "TOCOL" | "TOROW") {
        let ignore = ev.number_or(args, 1, 0.)? as i32;
        if !(0..=3).contains(&ignore) {
            return Err(CellError::Value);
        }
        let by_col = ev.bool_or(args, 2, false)?;
        let mut data = Vec::new();
        for i in 0..a.data.len() {
            let v = if by_col {
                a.get(i % a.rows, i / a.rows)
            } else {
                &a.data[i]
            };
            if !(ignore & 1 != 0 && v.is_empty() || ignore & 2 != 0 && v.as_error().is_some()) {
                data.push(v.clone());
            }
        }
        let (rows, cols) = if name == "TOCOL" {
            (data.len(), 1)
        } else {
            (1, data.len())
        };
        reserve(ev, rows, cols)?;
        return Ok(Eval::Array(Array::new(rows, cols, data)));
    }
    let mut rows: Vec<_> = (0..a.rows).collect();
    let mut cols: Vec<_> = (0..a.cols).collect();
    match name {
        "FILTER" => {
            let mask = array_arg(ev, args, 1);
            let ids = if mask.rows == a.rows && mask.cols == 1 {
                &mut rows
            } else if mask.cols == a.cols && mask.rows == 1 {
                &mut cols
            } else {
                return Err(CellError::Value);
            };
            ids.clear();
            for (i, v) in mask.data.iter().enumerate() {
                if v.to_bool()? {
                    ids.push(i);
                }
            }
            if ids.is_empty() {
                return Ok(args
                    .get(2)
                    .map_or_else(|| Eval::error(CellError::Calc), |e| ev.eval(e)));
            }
        }
        "TAKE" | "DROP" => {
            for (k, ids) in [(1, &mut rows), (2, &mut cols)] {
                if matches!(args.get(k), None | Some(Expr::Missing)) {
                    continue;
                }
                let n = ev.number(args, k)? as i64;
                if n == 0 {
                    if name == "DROP" {
                        continue;
                    }
                    return Err(CellError::Calc);
                }
                let count = ids.len().min(n.unsigned_abs() as usize);
                if name == "TAKE" {
                    if n > 0 {
                        ids.truncate(count);
                    } else {
                        ids.drain(..ids.len() - count);
                    }
                } else if n > 0 {
                    ids.drain(..count);
                } else {
                    ids.truncate(ids.len() - count);
                }
            }
        }
        "CHOOSECOLS" | "CHOOSEROWS" => {
            let ids = if name == "CHOOSECOLS" {
                &mut cols
            } else {
                &mut rows
            };
            let len = ids.len();
            ids.clear();
            for i in 1..args.len() {
                let k = ev.number(args, i)? as i64;
                if k == 0 || k.unsigned_abs() > len as u64 {
                    return Err(CellError::Value);
                }
                ids.push(if k < 0 {
                    len - k.unsigned_abs() as usize
                } else {
                    k as usize - 1
                });
            }
        }
        "SORTBY" => {
            let mut keys = Vec::new();
            let mut by_row = None;
            let mut cells = 0usize;
            for k in (1..args.len()).step_by(2) {
                let key = array_arg(ev, args, k);
                cells += key.data.len();
                if cells > 250_000 {
                    return Err(CellError::Num);
                }
                let vertical = key.cols == 1 && key.rows == a.rows;
                if !vertical && !(key.rows == 1 && key.cols == a.cols)
                    || by_row.is_some_and(|prior| prior != vertical)
                {
                    return Err(CellError::Value);
                }
                by_row = Some(vertical);
                let dir = ev.number_or(args, k + 1, 1.)?;
                if dir.abs() != 1. {
                    return Err(CellError::Value);
                }
                keys.push((key, dir));
            }
            let ids = if by_row == Some(true) {
                &mut rows
            } else {
                &mut cols
            };
            ids.sort_by(|&x, &y| {
                for (key, dir) in &keys {
                    let (a, b) = (&key.data[x], &key.data[y]);
                    let cmp = if *dir < 0. && !a.is_empty() && !b.is_empty() {
                        order(b, a)
                    } else {
                        order(a, b)
                    };
                    if !cmp.is_eq() {
                        return cmp;
                    }
                }
                Ordering::Equal
            });
        }
        "SORT" | "UNIQUE" => {
            let by_col = ev.bool_or(args, if name == "SORT" { 3 } else { 1 }, false)?;
            let (ids, size) = if by_col {
                (&mut cols, a.rows)
            } else {
                (&mut rows, a.cols)
            };
            let get = |i, j| if by_col { a.get(j, i) } else { a.get(i, j) };
            if name == "SORT" {
                let index = ev.number_or(args, 1, 1.)? as usize;
                let dir = ev.number_or(args, 2, 1.)?;
                if index == 0 || index > size || dir.abs() != 1. {
                    return Err(CellError::Value);
                }
                ids.sort_by(|&x, &y| {
                    let (a, b) = (get(x, index - 1), get(y, index - 1));
                    if dir < 0. && !a.is_empty() && !b.is_empty() {
                        order(b, a)
                    } else {
                        order(a, b)
                    }
                });
            } else {
                let once = ev.bool_or(args, 2, false)?;
                let cmp = |x, y| {
                    (0..size)
                        .map(|j| order(get(x, j), get(y, j)))
                        .find(|o| !o.is_eq())
                        .unwrap_or(Ordering::Equal)
                };
                ids.sort_by(|&x, &y| cmp(x, y));
                let mut keep = Vec::new();
                for group in ids.chunk_by(|&x, &y| cmp(x, y).is_eq()) {
                    if !once || group.len() == 1 {
                        keep.push(group[0]);
                    }
                }
                keep.sort_unstable();
                *ids = keep;
            }
        }
        _ => unreachable!(),
    }
    let count = reserve(ev, rows.len(), cols.len())?;
    let mut data = Vec::with_capacity(count);
    for &row in &rows {
        if ev.grid.interrupted() {
            return Err(CellError::Calc);
        }
        for &col in &cols {
            data.push(a.get(row, col).clone());
        }
    }
    Ok(Eval::Array(Array::new(rows.len(), cols.len(), data)))
}

fn stack(ev: &mut Evaluator, args: &[Expr], horizontal: bool) -> Result<Eval, CellError> {
    let (mut rows, mut cols) = (0usize, 0usize);
    let mut blocks = Vec::new();
    for i in 0..args.len() {
        let block = array_arg(ev, args, i);
        if horizontal {
            rows = rows.max(block.rows);
            cols += block.cols;
        } else {
            rows += block.rows;
            cols = cols.max(block.cols);
        }
        if rows.saturating_mul(cols) > ev.array_budget {
            return Err(CellError::Num);
        }
        blocks.push(block);
    }
    let count = reserve(ev, rows, cols)?;
    let mut data = vec![Value::Error(CellError::NA); count];
    let (mut r, mut c) = (0, 0);
    for block in blocks {
        if ev.grid.interrupted() {
            return Err(CellError::Calc);
        }
        for (i, value) in block.data.into_iter().enumerate() {
            data[(r + i / block.cols) * cols + c + i % block.cols] = value;
        }
        if horizontal {
            c += block.cols
        } else {
            r += block.rows
        }
    }
    Ok(Eval::Array(Array::new(rows, cols, data)))
}
