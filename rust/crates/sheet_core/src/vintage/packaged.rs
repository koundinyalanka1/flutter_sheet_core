//! Local formulas and stored values from Excel Binary Workbooks and early OpenOffice Calc.
//! Rebuild a clean workbook so unsupported tokens, macros, external targets and
//! unrelated package parts never enter the new spreadsheet.
use super::*;
use doc_opc::{rel, Package, PackageLimits};
use doc_xml::Element;
use std::collections::HashSet;

pub fn package(bytes: Vec<u8>, ext: &str, order: DateOrder) -> Result<Workbook> {
    if doc_cfb::is_cfb(&bytes) {
        return Err(SheetError::Unsupported(
            "This binary workbook is encrypted or uses another format.".into(),
        ));
    }
    let pkg = Package::open_with_limits(
        bytes,
        PackageLimits {
            max_part: 64 << 20,
            max_xml_part: 24 << 20,
            max_total: 128 << 20,
            ..PackageLimits::default()
        },
    )?;
    if !pkg.duplicate_parts().is_empty() {
        return Err(damaged());
    }
    if ext == "numbers" {
        return numbers(&pkg, order);
    }
    let mut import = Import::new(order, if ext == "sxc" { "sxc" } else { "xlsb" });
    import.book.sheets.clear();
    if ext == "sxc" {
        calc(&pkg, &mut import)?;
    } else {
        binary(&pkg, &mut import)?;
    }
    // A valid binary workbook may contain only named, empty worksheets.
    if ext == "xlsb" && !import.book.sheets.is_empty() {
        return Ok(import.book);
    }
    import.finish()
}

// Numbers tables do not carry Excel column widths. Estimate the longest
// line in digit widths, leaving room for padding. Bound long notes so a
// single cell cannot push every other column off screen.
fn label_width(text: &str) -> f64 {
    let mut longest = 0;
    let mut line = 0;
    for ch in text.chars() {
        if matches!(ch, '\n' | '\r') {
            line = 0;
            continue;
        }
        line += match ch {
            '\u{1100}'..='\u{115f}'
            | '\u{2e80}'..='\u{a4cf}'
            | '\u{ac00}'..='\u{d7a3}'
            | '\u{f900}'..='\u{faff}'
            | '\u{ff01}'..='\u{ff60}'
            | '\u{1f300}'..='\u{1faff}'
            | '\u{20000}'..='\u{3ffff}' => 2,
            _ => 1,
        };
        if line >= 49 {
            return 52.;
        }
        longest = longest.max(line);
    }
    f64::from(longest + 3)
}

#[test]
fn numbers_label_width_uses_the_widest_line_and_caps_long_notes() {
    assert_eq!(label_width("Beginning Balance"), 20.);
    assert_eq!(label_width("A\r\n支払金額\nUSD"), 11.);
    assert_eq!(label_width(&"W".repeat(10_000)), 52.);
}

fn numbers(pkg: &Package, order: DateOrder) -> Result<Workbook> {
    use crate::html::{clean_sheet_name, unique_sheet_name};
    use doc_iwork::{CellValue, Error};
    let tables = doc_iwork::workbook(pkg).map_err(|e| match e {
        Error::Limit => large(),
        Error::Unsupported => SheetError::Unsupported(
            "No supported Numbers table values were found. Check the original package for a preview.".into(),
        ),
        Error::Invalid => damaged(),
    })?;
    let mut import = Import::new(order, "numbers");
    import.book.sheets.clear();
    import.book.warnings.push(
        "Each table becomes a worksheet. Dates and durations use standard formats. Saved formula results may be out of date. Charts, controls and unsupported cells are omitted.".into(),
    );
    let mut unformatted_time = false;
    for table in tables {
        let label = if table.sheet.is_empty() || table.name == table.sheet {
            table.name
        } else {
            format!("{} - {}", table.sheet, table.name)
        };
        let name = unique_sheet_name(&import.book, &clean_sheet_name(&label));
        import.sheet(name, 0)?;
        for (r, c, cell) in table.cells {
            let (value, format) = match cell {
                CellValue::Number(n) => (Value::Number(n), None),
                CellValue::Bool(b) => (Value::Bool(b), None),
                CellValue::Text(t) => (Value::text(t), None),
                CellValue::DateTime(n)
                    if (1.0..crate::datetime::MAX_DATE_SERIAL + 1.).contains(&n) =>
                {
                    let display = if n.fract() == 0. {
                        ("yyyy-mm-dd", 13.)
                    } else {
                        ("yyyy-mm-dd hh:mm:ss", 23.)
                    };
                    (Value::Number(n), Some(display))
                }
                CellValue::Duration(n) if (0.0..=crate::datetime::MAX_DATE_SERIAL).contains(&n) => {
                    (Value::Number(n), Some(("[h]:mm:ss", 17.)))
                }
                CellValue::DateTime(n) | CellValue::Duration(n) => {
                    unformatted_time = true;
                    (Value::Number(n), None)
                }
            };
            let width = match &value {
                Value::Text(text) => label_width(text),
                _ => format.map_or(0., |(_, width)| width),
            };
            import.put(r, c, value)?;
            if width == 0. {
                continue;
            }
            let book = &mut import.book;
            let sheet = book.sheets.last_mut().ok_or_else(damaged)?;
            if let Some((fmt, _)) = format {
                let style = book.styles.intern(crate::style::CellStyle {
                    num_fmt: fmt.into(),
                    ..crate::style::CellStyle::base()
                });
                book.styles_changed = true;
                sheet
                    .cell_mut(CellRef::new(r, c))
                    .ok_or_else(damaged)?
                    .style = style;
            }
            if width > sheet.col_width(c) {
                let col = sheet.cols.entry(c).or_default();
                col.width = Some(width);
                col.custom_width = true;
            }
        }
    }
    if unformatted_time {
        import.book.warnings.push("Some dates or durations fall outside the XLSX display range and appear as numbers of days.".into());
    }
    import.finish()
}

// The BIFF12 type is one or two 7-bit groups, the length one to four.
// Never reserve memory based on the counts in a stream.
fn group(stream: &mut &[u8], max: usize) -> Result<usize> {
    let mut value = 0;
    for i in 0..max {
        let (&byte, rest) = stream.split_first().ok_or_else(damaged)?;
        *stream = rest;
        value |= usize::from(byte & 127) << (7 * i);
        if byte < 128 {
            return Ok(value);
        }
    }
    Err(damaged())
}

fn next<'a>(stream: &mut &'a [u8]) -> Result<(usize, &'a [u8])> {
    let id = group(stream, 2)?;
    let length = group(stream, 4)?;
    let data = stream.get(..length).ok_or_else(damaged)?;
    *stream = &stream[length..];
    Ok((id, data))
}

fn wide(b: &[u8], at: usize) -> Result<(String, usize)> {
    let count = dword(b, at)? as usize;
    if count > 32767 {
        return Err(large());
    }
    let end = at + 4 + count * 2;
    let chars = b
        .get(at + 4..end)
        .ok_or_else(damaged)?
        .chunks_exact(2)
        .map(|v| u16::from_le_bytes([v[0], v[1]]));
    let text = char::decode_utf16(chars)
        .collect::<std::result::Result<String, _>>()
        .map_err(|_| damaged())?;
    Ok((text, end))
}

// BIFF12 cell XF records reference built-in or custom number formats.
// Style XFs have the same record type but belong to a different collection.
fn binary_styles(mut stream: &[u8], book: &mut Workbook) -> Result<Vec<u32>> {
    let mut formats = std::collections::HashMap::new();
    let mut xfs = Vec::new();
    let mut cells = false;
    while !stream.is_empty() {
        let (kind, b) = next(&mut stream)?;
        match kind {
            0x269 => cells = true,
            0x26a => cells = false,
            0x2c if formats.len() < 4096 => {
                let format = wide(b, 2)?.0;
                if format.len() <= 1024 {
                    formats.insert(word(b, 0)?, format);
                }
            }
            0x2f if cells && xfs.len() < 65536 => xfs.push(word(b, 2)?),
            _ => {}
        }
    }
    Ok(number_styles(book, &xfs, &formats))
}

fn binary(pkg: &Package, import: &mut Import) -> Result<()> {
    let main = pkg.main_part()?;
    let rels = pkg.rels(&main)?;
    let mut strings = Vec::new();
    if let Some(part) = rels.first_part(rel::SHARED_STRINGS) {
        let data = pkg.read(&part)?;
        let mut stream = data.as_slice();
        let mut total = 0usize;
        while !stream.is_empty() {
            let (kind, b) = next(&mut stream)?;
            if kind == 0x13 {
                // BrtSSTItem: flags, then the plain text of a RichStr.
                let (s, _) = wide(b, 1)?;
                total = total.checked_add(s.len()).ok_or_else(large)?;
                if total > import.book.limits.max_string_bytes
                    || strings.len() >= import.book.limits.max_shared_strings
                {
                    return Err(large());
                }
                strings.push(Value::text(s));
            }
        }
    }
    let mut style_part = rels.first_part(rel::STYLES);
    let mut styles = Vec::new();
    let mut column_budget = 65536usize;
    import.book.warnings.clear();
    import.book.warnings.push("XLSB keeps supported local formulas, number formats and row and column sizes. Charts and macros are omitted. Save a new XLSX copy.".into());
    let mut cached = 0usize;
    let book = pkg.read(&main)?;
    let mut stream = book.as_slice();
    if next(&mut stream)?.0 != 0x83 {
        return Err(damaged());
    }
    let mut seen = HashSet::new();
    loop {
        let (kind, b) = next(&mut stream)?;
        match kind {
            0x84 => break,
            0x99 => import.book.date1904 = dword(b, 0)? & 1 != 0,
            0x9c => {
                let (id, at) = wide(b, 8)?;
                let (name, _) = wide(b, at)?;
                let r = rels.by_id(&id).ok_or_else(damaged)?;
                if !rel::is(&r.rel_type, rel::WORKSHEET) {
                    continue;
                }
                let part = rels.part_of(&r).ok_or_else(damaged)?;
                if !seen.insert(part.to_ascii_lowercase()) {
                    return Err(damaged());
                }
                import.sheet(name, dword(b, 0)?)?;
                if let Some(path) = style_part.take() {
                    styles = binary_styles(&pkg.read(&path)?, &mut import.book)?;
                }
                worksheet(
                    &pkg.read(&part)?,
                    &strings,
                    import,
                    &styles,
                    &mut column_budget,
                    &mut cached,
                )?;
            }
            _ => {}
        }
    }
    if cached != 0 {
        import.book.warnings.push(format!(
            "{cached} unsupported formulas use their stored results and will not update."
        ));
    }
    Ok(())
}

fn worksheet(
    mut stream: &[u8],
    strings: &[Value],
    import: &mut Import,
    styles: &[u32],
    column_budget: &mut usize,
    cached: &mut usize,
) -> Result<()> {
    if next(&mut stream)?.0 != 0x81 {
        return Err(damaged());
    }
    let mut row = None;
    let mut column = 0;
    let mut in_data = false;
    let mut complete = false;
    loop {
        let (id, b) = next(&mut stream)?;
        match id {
            0x82 if complete && !in_data => return Ok(()),
            0x91 if !in_data && !complete => in_data = true,
            0x92 if in_data => {
                in_data = false;
                complete = true;
            }
            0x82 | 0x91 | 0x92 => return Err(damaged()),
            0x3c if !in_data && b.len() >= 18 => {
                let first = dword(b, 0)?;
                let last = dword(b, 4)?;
                if first > last || last >= MAX_COLS {
                    return Err(damaged());
                }
                *column_budget = column_budget
                    .checked_sub((last - first + 1) as usize)
                    .ok_or_else(large)?;
                let sheet = import.book.sheets.last_mut().ok_or_else(damaged)?;
                for col in first..=last {
                    let info = sheet.cols.entry(col).or_default();
                    info.width = Some((dword(b, 8)? as f64 / 256.).min(255.));
                    info.hidden = word(b, 16)? & 1 != 0;
                    info.custom_width = true;
                }
            }
            0 if in_data => {
                let index = dword(b, 0)?;
                if index >= MAX_ROWS {
                    return Err(damaged());
                }
                if b.len() >= 12 && b[11] & 0x30 != 0 {
                    let sheet = import.book.sheets.last_mut().ok_or_else(damaged)?;
                    if sheet.rows.len() >= 100_000 {
                        return Err(large());
                    }
                    let info = sheet.rows.entry(index).or_default();
                    info.hidden = b[11] & 0x10 != 0;
                    if b[11] & 0x20 != 0 {
                        info.height = Some((word(b, 8)? as f64 / 20.).min(409.));
                        info.custom_height = true;
                    }
                }
                row = Some(index);
                column = 0;
            }
            1..=18 if in_data => {
                // Short cells omit the column and follow the preceding cell.
                let (kind, at) = if id >= 12 {
                    (id - 11, 4)
                } else {
                    column = dword(b, 0)?;
                    (id, 8)
                };
                let r = row.ok_or_else(damaged)?;
                let c = column;
                if r >= MAX_ROWS || c >= MAX_COLS || b.len() < at {
                    return Err(damaged());
                }
                column += 1;
                let value = match kind {
                    1 => continue,
                    2 => Value::Number(crate::xls::rk(dword(b, at)?)),
                    3 | 11 => crate::xls::error_value(*b.get(at).ok_or_else(damaged)?),
                    4 | 10 => Value::Bool(*b.get(at).ok_or_else(damaged)? != 0),
                    5 | 9 => real(b, at)?,
                    6 | 8 => Value::text(wide(b, at)?.0),
                    7 => strings
                        .get(dword(b, at)? as usize)
                        .ok_or_else(damaged)?
                        .clone(),
                    _ => continue,
                };
                import.put(r, c, value)?;
                if (8..=11).contains(&kind) {
                    // Cached result, two formula flag bytes, then CellParsedFormula.
                    let end = match kind {
                        8 => at + 4 + 2 * dword(b, at)? as usize,
                        9 => at + 8,
                        _ => at + 1,
                    };
                    let parsed = b
                        .get(end + 2..)
                        .and_then(crate::xls::formula::binary)
                        .map(|text| crate::model::Formula::new(&text))
                        .filter(|f| f.expr.is_some());
                    if let Some(formula) = parsed {
                        import.text = import
                            .text
                            .checked_add(formula.text.len())
                            .ok_or_else(large)?;
                        if import.text > import.book.limits.max_string_bytes {
                            return Err(large());
                        }
                        let sheet = import.book.sheets.last_mut().ok_or_else(damaged)?;
                        let cell = sheet.cell_mut(CellRef::new(r, c)).ok_or_else(damaged)?;
                        cell.formula = Some(Box::new(formula));
                    } else {
                        *cached += 1;
                    }
                }
                let style = (dword(b, at - 4)? & 0xffffff) as usize;
                if let Some(&id) = styles.get(style) {
                    let sheet = import.book.sheets.last_mut().ok_or_else(damaged)?;
                    if let Some(cell) = sheet.cell_mut(CellRef::new(r, c)) {
                        cell.style = id;
                    }
                }
            }
            _ => {}
        }
    }
}

// Pre-ODF Calc uses table:value-type and direct table children of office:body.
fn attribute<'a>(e: &'a Element, name: &str) -> Option<&'a str> {
    e.attrs
        .iter()
        .find(|a| a.local() == name)
        .map(|a| a.value.as_str())
}
fn repeat(e: &Element, name: &str) -> Result<u32> {
    attribute(e, name)
        .unwrap_or("1")
        .parse()
        .ok()
        .filter(|v| *v > 0)
        .ok_or_else(damaged)
}
fn calc_value(cell: &Element) -> Result<Option<Value>> {
    let s = match attribute(cell, "value-type") {
        Some("float" | "currency" | "percentage") => {
            return Ok(Some(Value::Number(
                attribute(cell, "value")
                    .and_then(|s| s.parse().ok())
                    .ok_or_else(damaged)?,
            )))
        }
        Some("boolean") => {
            return Ok(Some(Value::Bool(matches!(
                attribute(cell, "boolean-value"),
                Some("true" | "1")
            ))))
        }
        Some("date") => attribute(cell, "date-value"),
        Some("time") => attribute(cell, "time-value"),
        _ => attribute(cell, "string-value"),
    };
    let text = s.map(str::to_owned).unwrap_or_else(|| {
        cell.elements()
            .filter(|e| e.local() == "p")
            .map(Element::text)
            .collect::<Vec<_>>()
            .join("\n")
    });
    Ok((!text.is_empty()).then(|| Value::text(text)))
}
/// Convert only simple, local expressions. A cached value is safer than
/// rewriting a matrix, external reference or add-in call as an Excel formula.
fn calc_formula(cell: &Element) -> Option<(crate::formula::Expr, usize)> {
    use crate::formula::Expr;
    let raw = attribute(cell, "formula")?.trim();
    if raw.len() > 4096
        || raw.contains('#')
        || !raw.starts_with('=') && !raw.starts_with("oooc:=") && !raw.starts_with("of:=")
        || attribute(cell, "number-matrix-columns-spanned").is_some()
        || attribute(cell, "number-matrix-rows-spanned").is_some()
    {
        return None;
    }
    let text = crate::ods::formula::of_to_excel(raw);
    let expr = crate::formula::parse(&text).ok()?;
    let mut safe = true;
    let mut nodes = 0;
    expr.walk(&mut |e| {
        nodes += 1;
        safe &= match e {
            Expr::Call(name, _) => matches!(
                name.as_str(),
                "SUM"
                    | "AVERAGE"
                    | "MIN"
                    | "MAX"
                    | "COUNT"
                    | "COUNTA"
                    | "ROUND"
                    | "ABS"
                    | "IF"
                    | "AND"
                    | "OR"
                    | "NOT"
                    | "TRUE"
                    | "FALSE"
                    | "DATE"
                    | "DAY"
                    | "MONTH"
                    | "YEAR"
                    | "TIME"
                    | "PRODUCT"
                    | "SUMIF"
                    | "COUNTIF"
            ),
            Expr::Ref(r) => r.sheet.is_none() && r.last_sheet.is_none() && r.area.is_some(),
            Expr::Name(_) | Expr::Structured(_) | Expr::Array(_) => false,
            _ => true,
        };
    });
    (safe && nodes <= 256).then_some((expr, nodes))
}

fn calc_display(cell: &Element, value: &mut Option<Value>) -> Option<(&'static str, f64)> {
    let kind = attribute(cell, "value-type")?;
    if kind == "percentage" {
        return Some(("0.00%", 12.));
    }
    let Some(Value::Text(raw)) = value else {
        return None;
    };
    let (serial, display) = match kind {
        "date" => {
            let n = crate::datetime::iso_to_serial(raw, false)?;
            let style = if raw.contains('T') {
                ("yyyy-mm-dd hh:mm:ss", 23.)
            } else {
                ("yyyy-mm-dd", 13.)
            };
            (n, style)
        }
        "time" => (crate::datetime::iso_duration_days(raw)?, ("[h]:mm:ss", 17.)),
        _ => return None,
    };
    if !(0.0..crate::datetime::MAX_DATE_SERIAL + 1.).contains(&serial) {
        return None;
    }
    *value = Some(Value::Number(serial));
    Some(display)
}

fn calc(pkg: &Package, import: &mut Import) -> Result<()> {
    use crate::formula::adjust::offset_references;
    use crate::model::Formula;
    let mut nodes_left = 1_000_000usize;
    let mut cached = 0u64;
    let mut missing = false;
    import.book.warnings.clear();
    import.book.warnings.push("Calc import keeps supported local formulas, dates, durations and percentages. Charts, links and some formatting are omitted. Save an XLSX copy.".into());
    let doc = pkg.read_xml("content.xml")?;
    let body = doc
        .root
        .elements()
        .find(|e| e.local() == "body")
        .ok_or_else(damaged)?;
    for table in body.elements().filter(|e| e.local() == "table") {
        let name = attribute(table, "name").ok_or_else(damaged)?.to_owned();
        import.sheet(
            name,
            u32::from(attribute(table, "display") == Some("false")),
        )?;
        let mut r = 0u32;
        let mut parents = vec![table.elements()];
        while let Some(children) = parents.last_mut() {
            let Some(row) = children.next() else {
                parents.pop();
                continue;
            };
            match row.local() {
                "table-header-rows" | "table-row-group" | "table-rows" => {
                    parents.push(row.elements());
                    continue;
                }
                "table-row" => (),
                _ => continue,
            }
            let rend = r
                .checked_add(repeat(row, "number-rows-repeated")?)
                .filter(|&v| v <= MAX_ROWS)
                .ok_or_else(large)?;
            let mut c = 0u32;
            for cell in row
                .elements()
                .filter(|e| matches!(e.local(), "table-cell" | "covered-table-cell"))
            {
                let end = c
                    .checked_add(repeat(cell, "number-columns-repeated")?)
                    .filter(|&v| v <= MAX_COLS)
                    .ok_or_else(large)?;
                let count = u64::from(rend - r) * u64::from(end - c);
                let mut value = calc_value(cell)?;
                let display = calc_display(cell, &mut value);
                let expr = calc_formula(cell);
                if expr.is_none() && attribute(cell, "formula").is_some() {
                    if value.is_none() {
                        missing = true;
                    } else {
                        cached = cached.saturating_add(count);
                    }
                }
                if expr.is_some() || value.is_some() {
                    if count > (import.book.limits.max_cells - import.cells) as u64 {
                        return Err(large());
                    }
                    if let Some((_, size)) = &expr {
                        nodes_left = nodes_left
                            .checked_sub(size.checked_mul(count as usize).ok_or_else(large)?)
                            .ok_or_else(large)?;
                    }
                    let style = display.map(|(fmt, _)| {
                        import.book.styles_changed = true;
                        import.book.styles.intern(crate::style::CellStyle {
                            num_fmt: fmt.into(),
                            ..crate::style::CellStyle::base()
                        })
                    });
                    let index = import.book.sheets.len() - 1;
                    for i in r..rend {
                        for j in c..end {
                            let at = CellRef::new(i, j);
                            import.put(i, j, value.clone().unwrap_or(Value::Number(0.)))?;
                            let sheet = &mut import.book.sheets[index];
                            if let Some((_, width)) = display {
                                if width > sheet.col_width(j) {
                                    let info = sheet.cols.entry(j).or_default();
                                    info.width = Some(width);
                                    info.custom_width = true;
                                }
                            }
                            let target = sheet.cell_mut(at).ok_or_else(damaged)?;
                            target.style = style.unwrap_or_default();
                            if let Some((base, _)) = &expr {
                                let mut e = base.clone();
                                offset_references(&mut e, i64::from(i - r), i64::from(j - c));
                                let formula = Formula::from_expr(e);
                                import.text = import
                                    .text
                                    .checked_add(formula.text.len())
                                    .ok_or_else(large)?;
                                if import.text > import.book.limits.max_string_bytes {
                                    return Err(large());
                                }
                                target.formula = Some(Box::new(formula));
                                if value.is_none() || i != r || j != c {
                                    import.book.calc.needs_calc.push((index, at));
                                }
                            }
                        }
                    }
                }
                c = end;
            }
            r = rend;
        }
    }
    if cached > 0 {
        import.book.warnings.push(format!(
            "{cached} unsupported formulas use stored results and will not update."
        ));
    }
    if missing {
        import
            .book
            .warnings
            .push("Some unsupported formulas had no saved result. Their cells are blank.".into());
    }
    import.book.calc_missing();
    Ok(())
}
