//! Excel's inline LAMBDA helpers. No host functions, recursion or scripts.
use super::super::eval::{local_name, Array, Eval, Evaluator};
use super::{array_arg, arrays::reserve, Expr};
use crate::value::{CellError, Value};

pub(super) fn call(ev: &mut Evaluator, name: &str, args: &[Expr]) -> Option<Eval> {
    let arity = match name {
        "LAMBDA" => return Some(Eval::error(CellError::Calc)),
        "BYROW" | "BYCOL" if args.len() == 2 => 1,
        "REDUCE" | "SCAN" | "MAKEARRAY" if args.len() == 3 => 2,
        "MAP" if (2..=254).contains(&args.len()) => args.len() - 1,
        "BYROW" | "BYCOL" | "REDUCE" | "SCAN" | "MAKEARRAY" | "MAP" => {
            return Some(Eval::error(CellError::Value))
        }
        _ => return None,
    };
    let Some(Expr::Call(func, parts)) = args.last() else {
        // A named function can come from a definition or an add-in. Keep
        // Excel's saved value when we cannot resolve its body.
        ev.unsupported = true;
        return Some(Eval::error(CellError::Name));
    };
    if func != "LAMBDA" || parts.len() != arity + 1 {
        return Some(Eval::error(CellError::Value));
    }
    let mut params: Vec<String> = Vec::new();
    for p in &parts[..arity] {
        let Expr::Name(text) = p else {
            return Some(Eval::error(CellError::Value));
        };
        let key = local_name(text);
        if key.is_empty() || params.iter().any(|s| s.eq_ignore_ascii_case(key)) {
            return Some(Eval::error(CellError::Value));
        }
        params.push(key.into());
    }
    Some(run(ev, name, args, &params, &parts[arity]).unwrap_or_else(Eval::error))
}

fn run(
    ev: &mut Evaluator,
    name: &str,
    args: &[Expr],
    params: &[String],
    body: &Expr,
) -> Result<Eval, CellError> {
    let fold = matches!(name, "REDUCE" | "SCAN");
    let mut inputs = Vec::new();
    let (rows, cols) = if name == "MAKEARRAY" {
        let rows = ev.number(args, 0)? as usize;
        let cols = ev.number(args, 1)? as usize;
        if rows == 0 || cols == 0 {
            return Err(CellError::Value);
        }
        (rows, cols)
    } else {
        let first = array_arg(ev, args, usize::from(fold));
        let shape = (first.rows, first.cols);
        let mut cells = first.data.len();
        if cells > 250_000 {
            return Err(CellError::Num);
        }
        inputs.push(first);
        if name == "MAP" {
            for k in 1..params.len() {
                let next = array_arg(ev, args, k);
                if (next.rows, next.cols) != shape {
                    return Err(CellError::Value);
                }
                cells += next.data.len();
                if cells > 250_000 {
                    return Err(CellError::Num);
                }
                inputs.push(next);
            }
        }
        match name {
            "BYROW" => (shape.0, 1),
            "BYCOL" => (1, shape.1),
            _ => shape,
        }
    };
    let count = reserve(ev, rows, cols)?;
    let mut data = Vec::with_capacity(if name == "REDUCE" { 0 } else { count });
    let mut accumulator = if fold && !matches!(args[0], Expr::Missing) {
        Some(ev.eval_scalar(&args[0]))
    } else {
        None
    };
    let mut bytes = 0usize;
    for k in 0..count {
        if ev.grid.interrupted() {
            return Err(CellError::Calc);
        }
        let values = match name {
            "BYROW" => {
                let a = &inputs[0];
                vec![Eval::Array(Array::new(
                    1,
                    a.cols,
                    a.data[k * a.cols..(k + 1) * a.cols].to_vec(),
                ))]
            }
            "BYCOL" => {
                let a = &inputs[0];
                vec![Eval::Array(Array::new(
                    a.rows,
                    1,
                    (0..a.rows).map(|r| a.get(r, k).clone()).collect(),
                ))]
            }
            "MAKEARRAY" => vec![
                Eval::number((k / cols + 1) as f64),
                Eval::number((k % cols + 1) as f64),
            ],
            "MAP" => inputs
                .iter()
                .map(|a| Eval::Value(a.data[k].clone()))
                .collect(),
            _ => {
                let value = inputs[0].data[k].clone();
                if let Some(previous) = accumulator.take() {
                    vec![Eval::Value(previous), Eval::Value(value)]
                } else {
                    accumulator = Some(value.clone());
                    if name == "SCAN" {
                        data.push(value);
                    }
                    continue;
                }
            }
        };
        let result = ev.invoke(params, body, values);
        if let Value::Text(s) = &result {
            bytes = bytes.saturating_add(s.len());
            if bytes > 16 << 20 {
                return Err(CellError::Num);
            }
        }
        if fold {
            accumulator = Some(result.clone());
        }
        if name != "REDUCE" {
            data.push(result);
        }
    }
    if name == "REDUCE" {
        return Ok(Eval::Value(accumulator.unwrap_or(Value::Empty)));
    }
    Ok(Eval::Array(Array::new(rows, cols, data)))
}
