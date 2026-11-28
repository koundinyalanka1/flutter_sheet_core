//! Excel 2003 XML (SpreadsheetML 2003) workbooks: `<Workbook
//! xmlns="urn:schemas-microsoft-com:office:spreadsheet">`, often exported with
//! a `.xls` or `.xml` extension by ERP, accounting and government portals.
//!
//! Imported into the workbook model; saving writes an Excel workbook (`.xlsx`).

use std::collections::HashMap;
use std::sync::Arc;

use doc_xml::{Document, Element};

use crate::datetime::date_to_serial;
use crate::error::SheetError;
use crate::model::{Cell, ColInfo, Formula, Imported, RowInfo, Sheet, Workbook};
use crate::numfmt::DateOrder;
use crate::refs::{CellRef, Range, MAX_COLS, MAX_ROWS};
use crate::style::{Align, Border, CellStyle, ColorSpec, Edge, Fill, Font, StyleTable, Theme, Underline};
use crate::value::{CellError, Value};

const SS_NS: &str = "urn:schemas-microsoft-com:office:spreadsheet";
const MAX_SPAN: u32 = 1024;

/// Whether `bytes` look like a SpreadsheetML 2003 XML workbook.
pub fn is_spreadsheet_ml_2003(bytes: &[u8]) -> bool {
    let sample = &bytes[..bytes.len().min(8192)];
    let (text, _) = doc_xml::decode_bytes(sample);
    let trimmed = text.trim_start_matches('\u{FEFF}').trim_start();
    if !trimmed.starts_with('<') {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    lower.contains(SS_NS)
        || (lower.contains("mso-application") && lower.contains("excel.sheet") && lower.contains("<workbook"))
}

/// Read a SpreadsheetML 2003 XML workbook.
pub fn read(bytes: &[u8], date_order: DateOrder) -> Result<Workbook, SheetError> {
    let doc = Document::parse(bytes).map_err(|e| {
        if e.is_too_large() {
            SheetError::TooLarge(format!("This XML workbook is too large to open: {e}."))
        } else {
            SheetError::Corrupt(format!("This XML workbook is damaged: {e}."))
        }
    })?;
    if !doc.root.local().eq_ignore_ascii_case("Workbook") {
        return Err(SheetError::Unsupported("This XML file is not an Excel 2003 workbook.".into()));
    }

    let mut styles = StyleTable::new(vec![CellStyle::base()], Theme::default());
    let mut style_ids: HashMap<String, u32> = HashMap::new();
    if let Some(styles_el) = doc.root.elements().find(|e| e.local() == "Styles") {
        parse_styles(styles_el, &mut styles, &mut style_ids);
    }

    let mut wb = Workbook {
        styles,
        date_order,
        format: None,
        imported: Some(Imported::Xml2003),
        ..Workbook::default()
    };
    wb.warnings.push(
        "This is an Excel 2003 XML workbook. It will be saved as an Excel workbook (.xlsx).".into(),
    );

    let limits = wb.limits;
    let mut total_cells: usize = 0;

    for ws in doc.root.elements().filter(|e| e.local() == "Worksheet") {
        let name = ss_attr(ws, "Name").unwrap_or("Sheet1");
        let name = unique_name(&wb, name);
        let mut sheet = Sheet::new(name);
        sheet.modified = true;

        if let Some(table) = ws.elements().find(|e| e.local() == "Table") {
            let mut col_idx: u32 = 0;
            for col_el in table.elements().filter(|e| e.local() == "Column") {
                if let Some(idx) = ss_attr(col_el, "Index").and_then(|v| v.parse::<u32>().ok()) {
                    col_idx = idx.saturating_sub(1);
                }
                let span = ss_attr(col_el, "Span").and_then(|v| v.parse::<u32>().ok()).unwrap_or(0).min(MAX_SPAN);
                let width = ss_attr(col_el, "Width")
                    .and_then(|v| v.parse::<f64>().ok())
                    .filter(|w| w.is_finite() && *w >= 0.0)
                    .map(|pt| (pt / 5.25).clamp(0.0, 255.0));
                let hidden = ss_attr(col_el, "Hidden") == Some("1");
                let st = ss_attr(col_el, "StyleID").and_then(|id| style_ids.get(id).copied());
                for offset in 0..=span {
                    let c = col_idx.saturating_add(offset);
                    if c >= MAX_COLS {
                        break;
                    }
                    if width.is_some() || hidden || st.is_some() {
                        sheet.cols.insert(
                            c,
                            ColInfo {
                                width,
                                hidden,
                                style: st,
                                custom_width: width.is_some(),
                                extra: Vec::new(),
                            },
                        );
                    }
                }
                col_idx = col_idx.saturating_add(span).saturating_add(1);
            }

            let mut row_idx: u32 = 0;
            for row_el in table.elements().filter(|e| e.local() == "Row") {
                if let Some(idx) = ss_attr(row_el, "Index").and_then(|v| v.parse::<u32>().ok()) {
                    row_idx = idx.saturating_sub(1);
                }
                if row_idx >= MAX_ROWS {
                    break;
                }
                let height = ss_attr(row_el, "Height")
                    .and_then(|v| v.parse::<f64>().ok())
                    .filter(|h| h.is_finite() && *h >= 0.0)
                    .map(|h| h.clamp(0.0, 409.0));
                let hidden = ss_attr(row_el, "Hidden") == Some("1");
                let row_st = ss_attr(row_el, "StyleID").and_then(|id| style_ids.get(id).copied());
                if height.is_some() || hidden || row_st.is_some() {
                    sheet.rows.insert(
                        row_idx,
                        RowInfo {
                            height,
                            hidden,
                            custom_height: height.is_some(),
                            style: row_st,
                            extra: Vec::new(),
                        },
                    );
                }

                let mut cell_col: u32 = 0;
                for cell_el in row_el.elements().filter(|e| e.local() == "Cell") {
                    if let Some(idx) = ss_attr(cell_el, "Index").and_then(|v| v.parse::<u32>().ok()) {
                        cell_col = idx.saturating_sub(1);
                    }
                    if cell_col >= MAX_COLS {
                        break;
                    }
                    let merge_across = ss_attr(cell_el, "MergeAcross")
                        .and_then(|v| v.parse::<u32>().ok())
                        .unwrap_or(0)
                        .min(MAX_SPAN);
                    let merge_down = ss_attr(cell_el, "MergeDown")
                        .and_then(|v| v.parse::<u32>().ok())
                        .unwrap_or(0)
                        .min(MAX_SPAN);
                    let style = ss_attr(cell_el, "StyleID")
                        .and_then(|id| style_ids.get(id).copied())
                        .or(row_st)
                        .unwrap_or(0);

                    let at = CellRef::new(row_idx, cell_col);
                    let formula = ss_attr(cell_el, "Formula")
                        .and_then(|f| f.trim().strip_prefix('='))
                        .and_then(|body| {
                            let converted = r1c1_to_a1(body, at).unwrap_or_else(|| body.to_owned());
                            (!converted.trim().is_empty()).then(|| Box::new(Formula::new(&converted)))
                        });

                    let value = if let Some(data_el) = cell_el.elements().find(|e| e.local() == "Data") {
                        let ty = ss_attr(data_el, "Type").unwrap_or("String");
                        let text = data_el.text();
                        parse_data(ty, &text)
                    } else {
                        Value::Empty
                    };

                    let cell = Cell { value, formula, style, extra: None };
                    if !cell.is_blank() || merge_across > 0 || merge_down > 0 {
                        total_cells += 1;
                        if total_cells > limits.max_cells {
                            return Err(SheetError::TooLarge(
                                "This spreadsheet has more cells than this app can hold.".into(),
                            ));
                        }
                        sheet.set(at, cell);
                        if merge_across > 0 || merge_down > 0 {
                            let end_r = row_idx.saturating_add(merge_down).min(MAX_ROWS - 1);
                            let end_c = cell_col.saturating_add(merge_across).min(MAX_COLS - 1);
                            sheet.merges.push(Range::new(at, CellRef::new(end_r, end_c)));
                        }
                    }
                    cell_col = cell_col.saturating_add(merge_across).saturating_add(1);
                }
                row_idx = row_idx.saturating_add(1);
            }
        }
        sheet.invalidate_used();
        wb.sheets.push(sheet);
    }

    if wb.sheets.is_empty() {
        wb.sheets.push(Sheet::new("Sheet1"));
    }
    Ok(wb)
}

fn ss_attr<'a>(el: &'a Element, local: &str) -> Option<&'a str> {
    el.attrs.iter().find(|a| a.local() == local).map(|a| a.value.as_str())
}

fn unique_name(wb: &Workbook, raw: &str) -> String {
    let base: String = raw
        .trim()
        .chars()
        .filter(|c| !matches!(c, ':' | '\\' | '/' | '?' | '*' | '[' | ']'))
        .take(31)
        .collect();
    let base = base.trim_matches('\'').trim();
    let desired = if base.is_empty() || base.eq_ignore_ascii_case("history") { "Sheet1" } else { base };
    if wb.sheet_index(desired).is_none() {
        return desired.to_owned();
    }
    wb.unused_sheet_name(desired)
}

fn parse_data(ty: &str, text: &str) -> Value {
    match ty {
        "Number" => text.trim().parse::<f64>().ok().filter(|n| n.is_finite()).map(Value::Number).unwrap_or_else(|| Value::Text(Arc::from(text))),
        "Boolean" => Value::Bool(text.trim() == "1" || text.trim().eq_ignore_ascii_case("true")),
        "Error" => CellError::parse(text.trim()).map(Value::Error).unwrap_or_else(|| Value::Text(Arc::from(text))),
        "DateTime" => parse_iso_datetime(text.trim()).map(Value::Number).unwrap_or_else(|| Value::Text(Arc::from(text))),
        _ => Value::Text(Arc::from(text)),
    }
}

fn parse_iso_datetime(s: &str) -> Option<f64> {
    let (date_part, time_part) = s.split_once('T').unwrap_or((s, ""));
    let mut parts = date_part.split('-');
    let y: i32 = parts.next()?.parse().ok()?;
    let m: u32 = parts.next()?.parse().ok()?;
    let d: u32 = parts.next()?.parse().ok()?;
    let day = date_to_serial(i64::from(y), i64::from(m), i64::from(d), false)? as f64;
    if time_part.is_empty() {
        return Some(day);
    }
    let tp = time_part.trim_end_matches('Z');
    let mut tparts = tp.split(':');
    let h: f64 = tparts.next().and_then(|v| v.parse().ok()).unwrap_or(0.0);
    let min: f64 = tparts.next().and_then(|v| v.parse().ok()).unwrap_or(0.0);
    let sec: f64 = tparts.next().and_then(|v| v.parse().ok()).unwrap_or(0.0);
    Some(day + (h * 3600.0 + min * 60.0 + sec) / 86400.0)
}

fn parse_styles(el: &Element, table: &mut StyleTable, map: &mut HashMap<String, u32>) {
    // First collect raw styles to support Parent inheritance.
    let mut raw: HashMap<String, &Element> = HashMap::new();
    for s in el.elements().filter(|e| e.local() == "Style") {
        if let Some(id) = ss_attr(s, "ID") {
            raw.insert(id.to_owned(), s);
        }
    }
    for (&ref id, _) in &raw {
        let resolved = resolve_style(id, &raw, 0);
        let idx = table.intern(resolved);
        map.insert(id.clone(), idx);
    }
}

fn resolve_style(id: &str, raw: &HashMap<String, &Element>, depth: usize) -> CellStyle {
    let Some(&el) = raw.get(id) else { return CellStyle::base() };
    let mut st = match ss_attr(el, "Parent") {
        Some(parent) if depth < 8 && parent != id => resolve_style(parent, raw, depth + 1),
        _ => CellStyle::base(),
    };
    for child in el.elements() {
        match child.local() {
            "Font" => {
                let mut f: Font = st.font.clone();
                if let Some(name) = ss_attr(child, "FontName") {
                    f.name = name.to_owned();
                }
                if let Some(sz) = ss_attr(child, "Size").and_then(|v| v.parse::<f64>().ok()).filter(|v| v.is_finite()) {
                    f.size = (sz * 100.0).round().clamp(600.0, 7200.0) as u32;
                }
                if let Some(b) = ss_attr(child, "Bold") {
                    f.bold = b == "1";
                }
                if let Some(it) = ss_attr(child, "Italic") {
                    f.italic = it == "1";
                }
                if let Some(u) = ss_attr(child, "Underline") {
                    f.underline = if u.eq_ignore_ascii_case("None") { Underline::None } else { Underline::Single };
                }
                if let Some(s) = ss_attr(child, "StrikeThrough") {
                    f.strike = s == "1";
                }
                if let Some(c) = ss_attr(child, "Color").and_then(ColorSpec::parse_hex) {
                    f.color = Some(c);
                }
                st.font = f;
            }
            "Interior" => {
                if let Some(c) = ss_attr(child, "Color").and_then(ColorSpec::parse_hex) {
                    let pat = ss_attr(child, "Pattern").unwrap_or("Solid");
                    if !pat.eq_ignore_ascii_case("None") {
                        st.fill = Fill::solid(c);
                    }
                }
            }
            "Borders" => {
                let mut b: Border = st.border.clone();
                for edge_el in child.elements().filter(|e| e.local() == "Border") {
                    let pos = ss_attr(edge_el, "Position").unwrap_or("");
                    let ls = ss_attr(edge_el, "LineStyle").unwrap_or("Continuous");
                    let weight = ss_attr(edge_el, "Weight").and_then(|v| v.parse::<u32>().ok()).unwrap_or(1);
                    let style_name = match (ls, weight) {
                        ("None", _) | (_, 0) => continue,
                        ("Dot", _) => "dotted",
                        ("Dash", _) => "dashed",
                        ("Double", _) => "double",
                        (_, 2) => "medium",
                        (_, 3..) => "thick",
                        _ => "thin",
                    };
                    let color = ss_attr(edge_el, "Color").and_then(ColorSpec::parse_hex);
                    let edge = Some(Edge { style: style_name.into(), color });
                    match pos {
                        "Left" => b.left = edge,
                        "Right" => b.right = edge,
                        "Top" => b.top = edge,
                        "Bottom" => b.bottom = edge,
                        _ => {}
                    }
                }
                st.border = b;
            }
            "Alignment" => {
                let mut a: Align = st.align.clone();
                if let Some(h) = ss_attr(child, "Horizontal") {
                    a.horizontal = match h {
                        "Left" => "left",
                        "Center" => "center",
                        "Right" => "right",
                        "Justify" => "justify",
                        _ => "",
                    }
                    .into();
                }
                if let Some(v) = ss_attr(child, "Vertical") {
                    a.vertical = match v {
                        "Top" => "top",
                        "Center" => "center",
                        "Bottom" => "bottom",
                        _ => "",
                    }
                    .into();
                }
                if let Some(w) = ss_attr(child, "WrapText") {
                    a.wrap = w == "1";
                }
                st.align = a;
            }
            "NumberFormat" => {
                if let Some(fmt) = ss_attr(child, "Format") {
                    st.num_fmt = match fmt {
                        "Short Date" => "dd/mm/yyyy".into(),
                        "Percent" => "0.00%".into(),
                        "Currency" => "$#,##0.00".into(),
                        "Fixed" => "0.00".into(),
                        "Standard" => "#,##0.00".into(),
                        other => other.to_owned(),
                    };
                }
            }
            _ => {}
        }
    }
    st
}

/// Best-effort conversion of simple R1C1 references (`R[-1]C`, `R1C2`, `RC[-2]`)
/// in SpreadsheetML 2003 formulas to A1 syntax.
fn r1c1_to_a1(formula: &str, base: CellRef) -> Option<String> {
    let bytes = formula.as_bytes();
    let mut out = String::with_capacity(formula.len());
    let mut i = 0;
    let mut in_quotes = false;
    let mut changed = false;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' {
            in_quotes = !in_quotes;
            out.push('"');
            i += 1;
            continue;
        }
        if !in_quotes
            && (b == b'R' || b == b'r')
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric() && bytes[i - 1] != b'_')
        {
            if let Some((a1, next_i)) = parse_r1c1_ref(formula, i, base) {
                out.push_str(&a1);
                i = next_i;
                changed = true;
                continue;
            }
        }
        let ch = formula[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    changed.then_some(out)
}

fn parse_r1c1_ref(s: &str, start: usize, base: CellRef) -> Option<(String, usize)> {
    let bytes = s.as_bytes();
    let mut i = start + 1; // past 'R'
    let (row, abs_r, i2) = parse_r1c1_axis(s, i, base.row as i64)?;
    i = i2;
    if !matches!(bytes.get(i), Some(b'C') | Some(b'c')) {
        return None;
    }
    i += 1;
    let (col, abs_c, i3) = parse_r1c1_axis(s, i, base.col as i64)?;
    if bytes.get(i3).is_some_and(|&b| b.is_ascii_alphanumeric() || b == b'(' || b == b'_') {
        return None;
    }
    if row < 0 || col < 0 || row >= MAX_ROWS as i64 || col >= MAX_COLS as i64 {
        return None;
    }
    let cr = CellRef::new(row as u32, col as u32);
    let col_str = crate::refs::col_to_letters(cr.col);
    let a1 = format!(
        "{}{col_str}{}{}",
        if abs_c { "$" } else { "" },
        if abs_r { "$" } else { "" },
        cr.row + 1
    );
    Some((a1, i3))
}

fn parse_r1c1_axis(s: &str, i: usize, base: i64) -> Option<(i64, bool, usize)> {
    let bytes = s.as_bytes();
    if bytes.get(i) == Some(&b'[') {
        let close = s[i + 1..].find(']')?;
        let delta: i64 = s[i + 1..i + 1 + close].parse().ok()?;
        Some((base + delta, false, i + 1 + close + 1))
    } else if bytes.get(i).is_some_and(|b| b.is_ascii_digit()) {
        let mut j = i;
        while bytes.get(j).is_some_and(|b| b.is_ascii_digit()) {
            j += 1;
        }
        let n: i64 = s[i..j].parse().ok()?;
        Some((n - 1, true, j))
    } else {
        Some((base, false, i))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Format;

    #[test]
    fn opens_spreadsheetml_2003_saved_as_xls() {
        let xml = r##"<?xml version="1.0" encoding="UTF-8"?>
<?mso-application progid="Excel.Sheet"?>
<Workbook xmlns="urn:schemas-microsoft-com:office:spreadsheet"
          xmlns:ss="urn:schemas-microsoft-com:office:spreadsheet">
  <Styles>
    <Style ss:ID="hdr">
      <Font ss:Bold="1" ss:Color="#FFFFFF" ss:Size="12"/>
      <Interior ss:Color="#103D89" ss:Pattern="Solid"/>
    </Style>
  </Styles>
  <Worksheet ss:Name="Summary">
    <Table>
      <Row>
        <Cell ss:MergeAcross="2" ss:StyleID="hdr"><Data ss:Type="String">Monthly Report</Data></Cell>
      </Row>
      <Row>
        <Cell><Data ss:Type="Number">10</Data></Cell>
        <Cell><Data ss:Type="Number">25</Data></Cell>
        <Cell ss:Formula="=SUM(RC[-2]:RC[-1])"><Data ss:Type="Number">35</Data></Cell>
      </Row>
    </Table>
  </Worksheet>
</Workbook>"##;
        let mut wb = Workbook::open(xml.as_bytes().to_vec(), "report.xls", DateOrder::Dmy).unwrap();
        assert_eq!(wb.imported, Some(Imported::Xml2003));
        assert_eq!(wb.save_format(), Format::Xlsx);
        assert_eq!(wb.sheets[0].name, "Summary");
        assert_eq!(wb.sheets[0].value(CellRef::new(0, 0)), Value::Text(Arc::from("Monthly Report")));
        assert_eq!(wb.sheets[0].merges, vec![Range::new(CellRef::new(0, 0), CellRef::new(0, 2))]);
        assert_eq!(wb.sheets[0].value(CellRef::new(1, 0)), Value::Number(10.0));
        assert_eq!(wb.sheets[0].cell(CellRef::new(1, 2)).unwrap().formula.as_ref().unwrap().text, "SUM(A2:B2)");
        let saved = wb.to_bytes(Format::Xlsx).unwrap();
        Workbook::check_saved(Format::Xlsx, &saved).unwrap();
    }
}
