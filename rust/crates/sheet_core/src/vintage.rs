//! Import older spreadsheets as a separate workbook. Decode supported
//! local BIFF2–5 formulas. Never follow links or execute macros or queries.
use crate::numfmt::DateOrder;
use crate::refs::{MAX_COLS, MAX_ROWS};
use crate::{Cell, CellRef, Imported, Sheet, SheetError, Value, Workbook};
use doc_encoding::Encoding;

mod packaged;
pub use packaged::package;

type Result<T> = std::result::Result<T, SheetError>;
fn damaged() -> SheetError {
    SheetError::Corrupt("The spreadsheet has missing or invalid records.".into())
}
fn large() -> SheetError {
    SheetError::TooLarge("The spreadsheet exceeds the import limit.".into())
}
fn bytes<const N: usize>(b: &[u8], i: usize) -> Result<[u8; N]> {
    b.get(i..i.checked_add(N).ok_or_else(damaged)?)
        .and_then(|s| s.try_into().ok())
        .ok_or_else(damaged)
}
fn word(b: &[u8], i: usize) -> Result<u16> {
    Ok(u16::from_le_bytes(bytes(b, i)?))
}
fn dword(b: &[u8], i: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(bytes(b, i)?))
}
fn real(b: &[u8], i: usize) -> Result<Value> {
    let n = f64::from_le_bytes(bytes(b, i)?);
    if !n.is_finite() {
        return Err(damaged());
    }
    Ok(Value::Number(n))
}
struct Import {
    book: Workbook,
    cells: usize,
    text: usize,
}
impl Import {
    fn new(order: DateOrder, source: &'static str) -> Self {
        let mut book = Workbook::blank(order);
        book.imported = Some(Imported::Legacy(source));
        book.warnings.push(format!("{} import includes stored values only. Formatting, formulas and linked data may be missing. Save as a new XLSX file.",source.to_uppercase()));
        Self {
            book,
            cells: 0,
            text: 0,
        }
    }
    fn sheet(&mut self, name: String, visibility: u32) -> Result<()> {
        if self.book.sheets.len() >= 256 {
            return Err(large());
        }
        if !Workbook::valid_sheet_name(&name)
            || self
                .book
                .sheets
                .iter()
                .any(|s| s.name.eq_ignore_ascii_case(&name))
        {
            return Err(damaged());
        }
        use crate::model::SheetState;
        let mut sheet = Sheet::new(name);
        sheet.state = match visibility {
            0 => SheetState::Visible,
            1 => SheetState::Hidden,
            2 => SheetState::VeryHidden,
            _ => return Err(damaged()),
        };
        self.book.sheets.push(sheet);
        Ok(())
    }
    fn put(&mut self, r: u32, c: u32, value: Value) -> Result<()> {
        if r >= MAX_ROWS || c >= MAX_COLS {
            return Err(large());
        }
        if let Value::Number(n) = value {
            if !n.is_finite() {
                return Err(damaged());
            }
        }
        if let Value::Text(t) = &value {
            self.text = self.text.checked_add(t.len()).ok_or_else(large)?;
            if self.text > self.book.limits.max_string_bytes {
                return Err(large());
            }
        }
        self.cells += 1;
        if self.cells > self.book.limits.max_cells {
            return Err(large());
        }
        let sheet = self.book.sheets.last_mut().ok_or_else(damaged)?;
        sheet.set(CellRef::new(r, c), Cell::value(value));
        sheet.modified = true;
        Ok(())
    }
    fn finish(self) -> Result<Workbook> {
        if self.cells == 0 {
            return Err(SheetError::Unsupported(
                "No readable cell values were found in this file.".into(),
            ));
        }
        Ok(self.book)
    }
}
pub fn open(b: &[u8], ext: &str, order: DateOrder) -> Option<Result<Workbook>> {
    match ext {
        "dbf" => Some(dbf(b, order)),
        "wks" | "wk1" => Some(lotus(b, order)),
        "slk" | "sylk" | "dif" => Some(exchange(b, ext == "dif", order)),
        "xls" | "xlt" | "xlw" if early_biff(b) => Some(biff(b, order)),
        _ => None,
    }
}

// dBASE III/IV and compatible fixed-width records. Ignore deleted rows,
// never fetch companion memo files, and keep character IDs as strings.
fn dbf(b: &[u8], order: DateOrder) -> Result<Workbook> {
    if b.len() < 33 || !matches!(b[0], 0x03 | 0x83 | 0x8b | 0x04 | 0x30 | 0xf5) {
        return Err(damaged());
    }
    if b[15] != 0 {
        return Err(SheetError::Encrypted);
    }
    let rows = dword(b, 4)? as usize;
    let start = word(b, 8)? as usize;
    let stride = word(b, 10)? as usize;
    if start < 33 || start > b.len() || stride == 0 || rows > (b.len() - start) / stride {
        return Err(damaged());
    }
    let enc = Encoding::from_code_page(match b[29] {
        1 => 437,
        2 => 850,
        0x64 => 852,
        0x65 => 866,
        0xc9 => 1251,
        0xc8 => 1250,
        _ => 1252,
    })
    .unwrap_or(Encoding::WINDOWS_1252);
    let mut import = Import::new(order, "dbf");
    let mut fields = Vec::new();
    let mut at = 32;
    let mut offset = 1;
    while at < start && b[at] != 0x0d {
        if at + 32 > start {
            return Err(damaged());
        }
        let field = &b[at..at + 32];
        let width = field[16] as usize;
        if width == 0 || offset + width > stride {
            return Err(damaged());
        }
        let name = field[..11].split(|c| *c == 0).next().unwrap_or_default();
        import.put(0, fields.len() as u32, Value::text(enc.decode(name).text))?;
        fields.push((offset, width, field[11]));
        offset += width;
        at += 32;
    }
    if at >= start || fields.is_empty() {
        return Err(damaged());
    }
    if rows >= MAX_ROWS as usize || rows > import.book.limits.max_cells / fields.len() {
        return Err(large());
    }
    let mut r = 1;
    for row in b[start..].chunks_exact(stride).take(rows) {
        if row[0] == b'*' {
            continue;
        }
        if row[0] != b' ' {
            return Err(damaged());
        }
        for (c, &(pos, width, kind)) in fields.iter().enumerate() {
            let raw = &row[pos..pos + width];
            let text = enc.decode(raw).text;
            let s = text.trim_end_matches([' ', '\0']);
            let val = match kind {
                b'I' if width == 4 => Value::Number(i32::from_le_bytes(bytes(raw, 0)?) as f64),
                b'B' if width == 8 && b[0] == 0x30 => real(raw, 0)?,
                _ if s.is_empty() => continue,
                b'N' | b'F' if s.trim().len() <= 15 => s
                    .trim()
                    .parse()
                    .map(Value::Number)
                    .unwrap_or_else(|_| Value::text(s)),
                b'K' | b'N' | b'F' | b'C' => Value::text(s),
                b'L' if matches!(s, "T" | "t" | "Y" | "y") => Value::Bool(true),
                b'L' if matches!(s, "F" | "f" | "N" | "n") => Value::Bool(false),
                b'D' if s.len() == 8 && s.bytes().all(|x| x.is_ascii_digit()) => {
                    Value::text(format!("{}-{}-{}", &s[..4], &s[4..6], &s[6..]))
                }
                _ => continue,
            };
            import.put(r, c as u32, val)?;
        }
        r += 1;
    }
    if fields
        .iter()
        .any(|f| !matches!(f.2, b'C' | b'N' | b'L' | b'F' | b'D' | b'I'))
    {
        import
            .book
            .warnings
            .push("Memo, binary and unsupported fields may be omitted.".into());
    }
    import.finish()
}

fn record<'a>(data: &mut &'a [u8]) -> Result<(u16, &'a [u8])> {
    let kind = word(data, 0)?;
    let size = word(data, 2)? as usize;
    let body = data.get(4..4 + size).ok_or_else(damaged)?;
    *data = &data[4 + size..];
    Ok((kind, body))
}
fn lotus(mut data: &[u8], order: DateOrder) -> Result<Workbook> {
    let (id, header) = record(&mut data)?;
    if id != 0 || !matches!(word(header, 0)?, 0x0404 | 0x0406) {
        return Err(SheetError::Unsupported(
            "Only Lotus 1-2-3 WKS and WK1 worksheets are supported.".into(),
        ));
    }
    let enc = Encoding::from_code_page(437).unwrap_or(Encoding::WINDOWS_1252);
    let mut import = Import::new(order, if header[0] == 4 { "wks" } else { "wk1" });
    loop {
        let (id, b) = record(&mut data)?;
        if id == 1 {
            break;
        }
        if id == 0x4b {
            return Err(SheetError::Encrypted);
        }
        let val = match id {
            13 => Value::Number(i16::from_le_bytes(bytes(b, 5)?) as f64),
            14 | 16 => real(b, 5)?,
            15 => Value::text(
                enc.decode(
                    b.get(6..)
                        .ok_or_else(damaged)?
                        .split(|c| *c == 0)
                        .next()
                        .unwrap_or_default(),
                )
                .text,
            ),
            _ => continue,
        };
        import.put(word(b, 3)? as u32, word(b, 1)? as u32, val)?;
    }
    import.finish()
}
fn constant(s: &str) -> Value {
    match s {
        "TRUE" => Value::Bool(true),
        "FALSE" => Value::Bool(false),
        _ if s.starts_with('"') && s.ends_with('"') && s.len() >= 2 => {
            Value::text(s[1..s.len() - 1].replace("\"\"", "\""))
        }
        _ => s
            .parse::<f64>()
            .map(Value::Number)
            .unwrap_or_else(|_| Value::text(s)),
    }
}
fn exchange(b: &[u8], dif: bool, order: DateOrder) -> Result<Workbook> {
    if b.len() > 32 << 20 {
        return Err(large());
    }
    let (decoded, _) = doc_encoding::decode_detected(b, Encoding::WINDOWS_1252);
    let mut lines = decoded
        .text
        .trim_start_matches('\u{feff}')
        .lines()
        .map(str::trim);
    let mut import = Import::new(order, if dif { "dif" } else { "slk" });
    if dif {
        if lines.next() != Some("TABLE") || !lines.any(|l| l == "DATA") {
            return Err(damaged());
        }
        lines.next();
        lines.next();
        let (mut r, mut c) = (0, 0);
        loop {
            let (kind, num) = lines
                .next()
                .and_then(|l| l.split_once(','))
                .ok_or_else(damaged)?;
            let content = lines.next().ok_or_else(damaged)?;
            match (kind, content) {
                ("-1", "BOT") => {
                    r += 1;
                    c = 0;
                    continue;
                }
                ("-1", "EOD") => break,
                ("0", _) if r > 0 => import.put(
                    r - 1,
                    c,
                    constant(if matches!(content, "TRUE" | "FALSE") {
                        content
                    } else {
                        num
                    }),
                )?,
                ("1", s) if r > 0 => import.put(r - 1, c, constant(s))?,
                _ => return Err(damaged()),
            }
            c += 1;
        }
    } else {
        if !lines.next().is_some_and(|s| s.starts_with("ID;")) {
            return Err(damaged());
        }
        let (mut x, mut y) = (1u32, 1u32);
        for line in lines {
            if line == "E" {
                break;
            }
            let Some(row) = line.strip_prefix("C;") else {
                continue;
            };
            // A doubled semicolon represents one literal semicolon.
            let mut fields = String::new();
            let mut it = row.chars().peekable();
            while let Some(ch) = it.next() {
                match ch {
                    ';' if it.peek() == Some(&';') => {
                        it.next();
                        fields.push(';')
                    }
                    ';' => fields.push('\0'),
                    '\0' => return Err(damaged()),
                    _ => fields.push(ch),
                }
            }
            let mut value = None;
            for part in fields.split('\0') {
                if let Some(n) = part.strip_prefix('X') {
                    x = n.parse().map_err(|_| damaged())?;
                }
                if let Some(n) = part.strip_prefix('Y') {
                    y = n.parse().map_err(|_| damaged())?;
                }
                if let Some(s) = part.strip_prefix('K') {
                    value = Some(constant(s));
                }
            }
            if let Some(v) = value {
                import.put(
                    y.checked_sub(1).ok_or_else(damaged)?,
                    x.checked_sub(1).ok_or_else(damaged)?,
                    v,
                )?;
            }
        }
    }
    import.finish()
}

fn number_styles(
    book: &mut Workbook,
    xfs: &[u16],
    formats: &std::collections::HashMap<u16, String>,
) -> Vec<u32> {
    let mut ids = std::collections::HashMap::new();
    xfs.iter()
        .map(|&id| {
            *ids.entry(id).or_insert_with(|| {
                let code = formats
                    .get(&id)
                    .cloned()
                    .or_else(|| crate::numfmt::builtin_format(id as u32, &book.format_options()));
                code.map_or(0, |num_fmt| {
                    book.styles_changed = true;
                    book.styles.intern(crate::style::CellStyle {
                        num_fmt,
                        ..crate::style::CellStyle::base()
                    })
                })
            })
        })
        .collect()
}

// Excel 2–4 worksheet streams and Excel 5/95 Book streams. BIFF5's
// BOUNDSHEET names and LABEL values use the workbook's single-byte code page.
pub fn early_biff(b: &[u8]) -> bool {
    matches!(word(b, 0), Ok(0x0009 | 0x0209 | 0x0409))
        || (word(b, 0) == Ok(0x0809) && word(b, 4) == Ok(0x0500))
}
pub fn biff(data: &[u8], order: DateOrder) -> Result<Workbook> {
    let mut input = data;
    let (_, head) = record(&mut input)?;
    let mut import = Import::new(order, "xls");
    let biff5 = word(data, 0)? == 0x0809;
    let mut formats = std::collections::HashMap::new();
    let mut xfs = Vec::new();
    let mut cached = 0usize;
    let version = if biff5 { "5/95" } else { "2–4" };
    import.book.warnings.clear();
    import.book.warnings.push(format!(
        "Excel {version} import keeps supported local formulas, number formats and sizes. Linked data, charts and some styling are omitted. Save a new XLSX copy."
    ));
    let mut enc = Encoding::WINDOWS_1252;
    let mut sheets = vec![];
    match word(head, 2)? {
        0x10 => sheets.push((0, "Sheet1".to_string(), 0)),
        5 => loop {
            let (id, b) = record(&mut input)?;
            match id {
                0x0a => break,
                0x2f => return Err(SheetError::Encrypted),
                0x42 => {
                    enc = Encoding::from_code_page(word(b, 0)? as u32)
                        .unwrap_or(Encoding::WINDOWS_1252)
                }
                0xe0 if biff5 && xfs.len() < 4096 => xfs.push(word(b, 2)?),
                0x41e if biff5 && formats.len() < 4096 => {
                    if let Some(&len) = b.get(2) {
                        if let Some(raw) = b.get(3..3 + len as usize) {
                            formats.insert(word(b, 0)?, enc.decode(raw).text);
                        }
                    }
                }
                0x22 => import.book.date1904 = word(b, 0)? != 0,
                0x85 if b.get(5) == Some(&0) => {
                    if sheets.len() >= 256 {
                        return Err(large());
                    }
                    let n = *b.get(6).ok_or_else(damaged)? as usize;
                    let name = enc.decode(b.get(7..7 + n).ok_or_else(damaged)?).text;
                    sheets.push((dword(b, 0)? as usize, name, u32::from(b[4])));
                }
                _ => {}
            }
        },
        _ => {
            return Err(SheetError::Unsupported(
                "This type of early Excel workbook is unsupported.".into(),
            ))
        }
    }
    import.book.sheets.clear();
    let styles = number_styles(&mut import.book, &xfs, &formats);
    let mut column_budget = 65536usize;
    let mut offsets = std::collections::HashSet::new();
    let mut budget = data.len();
    for (offset, name, visibility) in sheets {
        if !offsets.insert(offset) {
            return Err(damaged());
        }
        import.sheet(name, visibility)?;
        let mut stream = data.get(offset..).ok_or_else(damaged)?;
        // Some BIFF5 writers mark worksheet substreams as version 6
        // but keep the eight-byte BIFF5 BOF and single-byte LABEL records.
        let short_bof = offset != 0 && stream.starts_with(&[9, 8, 8, 0, 0, 6]);
        if !early_biff(stream) && !short_bof {
            return Err(damaged());
        }
        let (bof, head) = record(&mut stream)?;
        if word(head, 2)? != 0x10 {
            return Err(damaged());
        }
        // Before BIFF5, FORMAT records are an ordered, sheet-local list.
        // BIFF2 cells repeat the format index in the cell attributes.
        let mut local_styles = Vec::new();
        let mut local_xfs = Vec::new();
        let mut pending = None;
        loop {
            let (id, b) = record(&mut stream)?;
            budget = budget.checked_sub(4 + b.len()).ok_or_else(damaged)?;
            if id == 0x0a {
                break;
            }
            if id == 0x2f {
                return Err(SheetError::Encrypted);
            }
            if id == 0x42 {
                enc = Encoding::from_code_page(word(b, 0)? as u32).unwrap_or(enc);
                continue;
            }
            match (bof, id) {
                (_, 0x22) => {
                    import.book.date1904 = word(b, 0)? != 0;
                    continue;
                }
                (9 | 0x209, 0x1e) | (0x409, 0x41e) if local_styles.len() < 256 => {
                    let pos = if bof == 0x409 { 2 } else { 0 };
                    let n = *b.get(pos).ok_or_else(damaged)? as usize;
                    let raw = b.get(pos + 1..pos + 1 + n).ok_or_else(damaged)?;
                    let num_fmt = enc.decode(raw).text;
                    let style = if num_fmt.is_empty() || num_fmt.eq_ignore_ascii_case("General") {
                        0
                    } else {
                        import.book.styles_changed = true;
                        import.book.styles.intern(crate::style::CellStyle {
                            num_fmt,
                            ..crate::style::CellStyle::base()
                        })
                    };
                    local_styles.push(style);
                    continue;
                }
                (0x209, 0x243) | (0x409, 0x443) if local_xfs.len() < 4096 => {
                    local_xfs.push(*b.get(1).ok_or_else(damaged)? as usize);
                    continue;
                }
                _ => {}
            }
            if matches!(id, 0x7d | 0x208 | 0x55 | 0x225)
                || (bof == 9 && matches!(id, 0x24 | 8 | 0x25))
            {
                let sheet = import.book.sheets.last_mut().ok_or_else(damaged)?;
                match id {
                    0x24 | 0x7d if id == 0x24 || b.len() >= 10 => {
                        let (first, last, width, hidden) = if id == 0x24 {
                            let [start, end] = bytes(b, 0)?;
                            (u16::from(start), u16::from(end), word(b, 2)?, false)
                        } else {
                            (word(b, 0)?, word(b, 2)?, word(b, 4)?, word(b, 8)? & 1 != 0)
                        };
                        let width = f64::from(width) / 256.;
                        for col in first..=last.min(255) {
                            column_budget = column_budget.checked_sub(1).ok_or_else(large)?;
                            let info = sheet.cols.entry(col as u32).or_default();
                            info.width = Some(width.min(255.));
                            info.custom_width = true;
                            info.hidden = hidden;
                        }
                    }
                    8 | 0x208 if id == 8 || b.len() >= 14 => {
                        let height = word(b, 6)?;
                        let flags = if id == 8 {
                            if height & 0x8000 != 0 { continue; }
                            0x40
                        } else {
                            word(b, 12)?
                        };
                        if flags & 0x60 != 0 {
                            let info = sheet.rows.entry(word(b, 0)? as u32).or_default();
                            info.hidden = flags & 0x20 != 0;
                            if flags & 0x40 != 0 && height & 0x8000 == 0 {
                                info.height = Some((f64::from(height) / 20.).min(409.));
                                info.custom_height = true;
                            }
                        }
                    }
                    0x55 => sheet.default_col_width = f64::from(word(b, 0)?.min(254)) + 0.71,
                    0x25 | 0x225 => {
                        let height = if id == 0x25 { word(b, 0)? & 0x7fff } else { word(b, 2)? };
                        sheet.default_row_height = (f64::from(height) / 20.).clamp(1., 409.)
                    }
                    _ => {}
                }
                continue;
            }
            if matches!(id, 0x207 | 7) {
                if let Some((r, c)) = pending.take() {
                    let (pos, n) = if id == 7 {
                        (1, *b.first().ok_or_else(damaged)? as usize)
                    } else {
                        (2, word(b, 0)? as usize)
                    };
                    let text = enc.decode(b.get(pos..pos + n).ok_or_else(damaged)?).text;
                    if let Some(cell) = import
                        .book
                        .sheets
                        .last_mut()
                        .and_then(|s| s.cell_mut(CellRef::new(r, c)))
                    {
                        import.text = import.text.checked_add(text.len()).ok_or_else(large)?;
                        if import.text > import.book.limits.max_string_bytes {
                            return Err(large());
                        }
                        cell.value = Value::text(text);
                    }
                }
                continue;
            }
            if !matches!(id,2..=6|0x202..=0x206|0x406|0x27e|0xbd) {
                continue;
            }
            let r = word(b, 0)? as u32;
            let c = word(b, 2)? as u32;
            let at = if bof == 9 { 7 } else { 6 };
            let val = match id {
                2 | 0x202 => Value::Number(word(b, at)? as f64),
                3 | 0x203 => real(b, at)?,
                4 | 0x204 => {
                    let (i, n) = if id == 4 {
                        (at + 1, *b.get(at).ok_or_else(damaged)? as usize)
                    } else {
                        (at + 2, word(b, at)? as usize)
                    };
                    Value::text(enc.decode(b.get(i..i + n).ok_or_else(damaged)?).text)
                }
                5 | 0x205 => {
                    let [v, error] = bytes(b, at)?;
                    if error == 0 {
                        Value::Bool(v != 0)
                    } else {
                        crate::xls::error_value(v)
                    }
                }
                0x27e => Value::Number(crate::xls::rk(dword(b, 6)?)),
                0xbd => {
                    if b.len() < 12 || (b.len() - 6) % 6 != 0 {
                        return Err(damaged());
                    }
                    for i in 0..(b.len() - 6) / 6 {
                        let col = c + i as u32;
                        import.put(r, col, Value::Number(crate::xls::rk(dword(b, 6 + i * 6)?)))?;
                        if let Some(style) = styles.get(word(b, 4 + i * 6)? as usize) {
                            if let Some(cell) = import
                                .book
                                .sheets
                                .last_mut()
                                .and_then(|s| s.cell_mut(CellRef::new(r, col)))
                            {
                                cell.style = *style;
                            }
                        }
                    }
                    continue;
                }
                _ if word(b, at + 6)? == 0xffff => match b[at] {
                    0 => {
                        pending = Some((r, c));
                        Value::text("")
                    }
                    1 => Value::Bool(b[at + 2] != 0),
                    2 => crate::xls::error_value(b[at + 2]),
                    _ => continue,
                },
                _ => real(b, at)?,
            };
            import.put(r, c, val)?;
            let cell = import.book.sheets.last_mut()
                .and_then(|s| s.cell_mut(CellRef::new(r, c)))
                .ok_or_else(damaged)?;
            let xf = word(b, 4)? as usize;
            cell.style = match bof {
                9 => local_styles.get((b[5] & 0x3f) as usize),
                0x209 | 0x409 => local_xfs.get(xf).and_then(|&i| local_styles.get(i)),
                _ => styles.get(xf),
            }.copied().unwrap_or(0);
            if matches!(id, 6 | 0x206 | 0x406) {
                let formula = match (bof, id) {
                    (9 | 0x809, 6) | (0x209, 0x206) | (0x409, 0x406) =>
                        crate::xls::formula::early(b, bof, enc),
                    _ => None,
                }
                .map(|text| crate::model::Formula::new(&text))
                .filter(|f| f.expr.is_some());
                if let Some(f) = formula {
                    import.text = import.text.checked_add(f.text.len()).ok_or_else(large)?;
                    if import.text > import.book.limits.max_string_bytes {
                        return Err(large());
                    }
                    cell.formula = Some(Box::new(f));
                } else {
                    cached += 1;
                }
            }
        }
    }
    if cached != 0 {
        import.book.warnings.push(format!(
            "{cached} unsupported formulas use their stored results and will not update."
        ));
    }
    import.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Format;
    fn check(b: Vec<u8>, ext: &str, expected: Value) {
        let mut book = Workbook::open(b, &format!("old.{ext}"), DateOrder::Dmy).unwrap();
        assert!(!book.writes_back());
        assert_eq!(book.save_format(), Format::Xlsx);
        let xlsx = book.to_bytes(Format::Xlsx).unwrap();
        let saved = Workbook::open(xlsx, "new.xlsx", DateOrder::Dmy).unwrap();
        assert_eq!(
            saved.sheets[0].cell(CellRef::new(0, 0)).unwrap().value,
            expected
        );
    }
    #[test]
    fn numbers_creates_separate_sheets_and_keeps_cached_values_in_place() {
        let model = r#"<tabular-model name="Prices: USD"><grid numcols="3" numrows="8"><datasource>
        <t ct="0"><ct s="=not_a_formula"/></t><f ct="258"><fo fs="=3*2"/><r><rn v="6"/></r></f>
        <cb ct="254" v="1"/><d cell-date="0"/><du du="129600"/>
        <d ct="255" cell-date="43200"/><du du="-86400"/></datasource></grid></tabular-model>"#;
        let package = |data: &str| {
            let mut pkg = doc_opc::Package::empty();
            pkg.set("index.xml",format!(r#"<document><workspace-array><workspace workspace-name="Home"><page-info>{data}</page-info></workspace></workspace-array>
            <tabular-prototypes>{model}</tabular-prototypes></document>"#).into_bytes());
            pkg.save().unwrap()
        };
        let mut book =
            Workbook::open(package(&model.repeat(2)), "Prices.NUMBERS", DateOrder::Dmy).unwrap();
        assert!(!book.writes_back());
        assert_eq!(book.save_format(), Format::Xlsx);
        let bytes = book.to_bytes(Format::Xlsx).unwrap();
        let saved = Workbook::open(bytes, "copy.xlsx", DateOrder::Dmy).unwrap();
        assert_eq!(saved.sheets.len(), 2);
        assert_eq!(saved.sheets[0].name, "Home - Prices USD");
        assert_eq!(saved.sheets[1].name, "Home - Prices USD (2)");
        for sheet in &saved.sheets {
            let value = |r, c| sheet.cell(CellRef::new(r, c)).unwrap().value.clone();
            assert_eq!(value(0, 0), Value::text("=not_a_formula"));
            assert_eq!(value(1, 2), Value::Number(6.));
            assert_eq!(value(2, 0), Value::Bool(true));
            assert_eq!(value(2, 1), Value::Number(36892.));
            assert_eq!(value(2, 2), Value::Number(1.5));
            assert_eq!(value(3, 1), Value::Number(36892.5));
            assert_eq!(value(3, 2), Value::Number(-1.));
            let format = |r, c| {
                saved
                    .styles
                    .get(sheet.cell(CellRef::new(r, c)).unwrap().style)
                    .num_fmt
                    .as_str()
            };
            assert_eq!(format(2, 1), "yyyy-mm-dd");
            assert_eq!(format(2, 2), "[h]:mm:ss");
            assert_eq!(format(3, 1), "yyyy-mm-dd hh:mm:ss");
            assert_eq!(format(3, 2), "General");
            assert_eq!(sheet.col_width(0), 17.);
            assert_eq!(sheet.cols[&1].width, Some(23.));
            let elapsed = sheet.cell(CellRef::new(2, 2)).unwrap();
            let edit = crate::display::edit_text(&saved, elapsed);
            assert_eq!(edit, "36:00:00");
            assert!(matches!(
                crate::input::parse_input(&edit, &saved.format_options()),
                crate::input::Input::Number(n, _) if n == 1.5
            ));
        }
        for data in [
            "".into(),
            model.replace("258", "0"),
            model.replace("258", "4294967295"),
            model.replace("258", "3"),
            model.replace("v=\"6\"", "v=\"NaN\""),
        ] {
            assert!(Workbook::open(package(&data), "wrong.numbers", DateOrder::Dmy).is_err());
        }
    }

    #[test]
    fn old_calc_converts_typed_values_and_relative_formulas() {
        let mut pkg = doc_opc::Package::empty();
        pkg.set("content.xml", br#"<office:document-content xmlns:office="http://openoffice.org/2000/office" xmlns:table="http://openoffice.org/2000/table">
            <office:body><table:table table:name="Hours">
            <table:table-row>
              <table:table-cell table:value-type="float" table:value="8"/>
              <table:table-cell table:value-type="percentage" table:value="0.25"/>
              <table:table-cell table:value-type="date" table:date-value="2024-02-29"/>
              <table:table-cell table:value-type="time" table:time-value="PT36H"/>
              <table:table-cell table:formula="=SUM([.A1];[.B1])" table:number-columns-repeated="2"/>
              <table:table-cell table:formula="=DDE(&quot;app&quot;;&quot;file&quot;;&quot;cell&quot;)" table:value-type="float" table:value="99"/>
              <table:table-cell table:formula="=Unknown()"/>
            </table:table-row>
            <table:table-row table:number-rows-repeated="2">
              <table:table-cell table:formula="oooc:=[.A1]*[.$B$1]"/>
            </table:table-row></table:table></office:body></office:document-content>"#.to_vec());
        let mut wb = Workbook::open(pkg.save().unwrap(), "hours.sxc", DateOrder::Dmy).unwrap();
        assert_eq!(wb.sheets[0].value(CellRef::new(1, 0)), Value::Number(2.));
        assert_eq!(wb.sheets[0].value(CellRef::new(2, 0)), Value::Number(0.5));
        assert!(wb.warnings.iter().any(|w| w.contains("no saved result")));
        let bytes = wb.to_bytes(crate::model::Format::Xlsx).unwrap();
        let mut copy = Workbook::open(bytes, "hours.xlsx", DateOrder::Dmy).unwrap();
        let date = crate::datetime::iso_to_serial("2024-02-29", false).unwrap();
        let at = |c| copy.sheets[0].cell(CellRef::new(0, c)).unwrap();
        assert_eq!(at(2).value, Value::Number(date));
        assert_eq!(copy.styles.get(at(2).style).num_fmt, "yyyy-mm-dd");
        assert_eq!(copy.styles.get(at(1).style).num_fmt, "0.00%");
        assert_eq!(at(3).value, Value::Number(1.5));
        assert_eq!(at(4).value, Value::Number(8.25));
        assert_eq!(at(5).value, Value::Number(date + 0.25));
        assert_eq!(at(6).value, Value::Number(99.));
        assert!(at(6).formula.is_none());
        copy.apply(crate::edit::Op::SetCell { sheet: 0, at: CellRef::new(0, 0), input: "16".into() }).unwrap();
        assert_eq!(copy.sheets[0].value(CellRef::new(2, 0)), Value::Number(1.));
    }

    #[test]
    fn old_calc_repeated_values_and_limits() {
        fn package(rows: u32) -> Vec<u8> {
            let mut pkg = doc_opc::Package::empty();
            pkg.set("content.xml", format!(r#"<office:document-content xmlns:office="http://openoffice.org/2000/office" xmlns:table="http://openoffice.org/2000/table">
                <office:body><table:table table:name="Rent">
                <table:table-row table:number-rows-repeated="{rows}">
                <table:table-cell table:value-type="float" table:value="234.5" table:number-columns-repeated="3"/>
                </table:table-row></table:table></office:body></office:document-content>"#).into_bytes());
            pkg.save().unwrap()
        }
        check(package(3), "sxc", Value::Number(234.5));
        let book = Workbook::open(package(3), "old.sxc", DateOrder::Dmy).unwrap();
        assert_eq!(
            book.sheets[0].cell(CellRef::new(2, 2)).unwrap().value,
            Value::Number(234.5)
        );
        assert!(matches!(
            Workbook::open(package(u32::MAX), "old.sxc", DateOrder::Dmy),
            Err(SheetError::TooLarge(_))
        ));
    }

    #[test]
    fn binary_excel_values_and_truncation() {
        use doc_opc::{rel, Package, Rels};
        fn wide(s: &str) -> Vec<u8> {
            (s.encode_utf16().count() as u32)
                .to_le_bytes()
                .into_iter()
                .chain(s.encode_utf16().flat_map(u16::to_le_bytes))
                .collect()
        }
        let mut pkg = Package::empty();
        let mut rels = Rels::empty("");
        rels.add(&rel::uri(rel::OFFICE_DOCUMENT), "xl/workbook.bin");
        pkg.set_rels(&rels);
        let mut rels = Rels::empty("xl/workbook.bin");
        let id = rels.add(&rel::uri(rel::WORKSHEET), "xl/worksheets/sheet1.bin");
        rels.add(&rel::uri(rel::STYLES), "xl/styles.bin");
        pkg.set_rels(&rels);
        // BrtBeginCellXFs, BrtXF (built-in percent format), BrtEndCellXFs.
        pkg.set(
            "xl/styles.bin",
            vec![0xe9, 4, 4, 1, 0, 0, 0, 0x2f, 4, 0, 0, 10, 0, 0xea, 4, 0],
        );
        let fields = [[0; 8].to_vec(), wide(&id), wide("Report")].concat();
        let mut book = vec![0x83, 1, 0, 0x9c, 1, fields.len() as u8];
        book.extend(fields);
        book.extend([0x84, 1, 0]);
        pkg.set("xl/workbook.bin", book);
        let mut sheet = vec![0x81, 1, 0, 0x91, 1, 0, 0, 4, 0, 0, 0, 0, 5, 16];
        sheet.extend([0; 8]);
        sheet.extend(42.5f64.to_le_bytes());
        sheet.extend([0x0f, 5, 0, 0, 0, 0, 1]);
        // BrtFmlaNum at C1 is A1*2. D1 uses an unsupported shared expression.
        for (col, tokens) in [
            (2u8, vec![0x44, 0, 0, 0, 0, 0, 0xc0, 0x1e, 2, 0, 0x05]),
            (3, vec![0x01]),
        ] {
            sheet.extend([9, 26 + tokens.len() as u8, col, 0, 0, 0, 0, 0, 0, 0]);
            sheet.extend(85f64.to_le_bytes());
            sheet.extend([0, 0]);
            sheet.extend((tokens.len() as u32).to_le_bytes());
            sheet.extend(tokens);
            sheet.extend([0; 4]);
        }
        sheet.extend([0x92, 1, 0, 0x82, 1, 0]);
        pkg.set("xl/worksheets/sheet1.bin", sheet.clone());
        let file = pkg.save().unwrap();
        let mut book = Workbook::open(file.clone(), "new.xlsb", DateOrder::Dmy).unwrap();
        let bytes = book.to_bytes(Format::Xlsx).unwrap();
        assert!(book.warnings.iter().any(|w| w.contains("stored results")));
        let mut copy = Workbook::open(bytes, "copy.xlsx", DateOrder::Dmy).unwrap();
        copy.apply(crate::edit::Op::SetCell {
            sheet: 0,
            at: CellRef::new(0, 0),
            input: "18".into(),
        })
        .unwrap();
        assert_eq!(copy.sheets[0].value(CellRef::new(0, 2)), Value::Number(36.));
        assert_eq!(copy.sheets[0].value(CellRef::new(0, 3)), Value::Number(85.));
        let style = copy.sheets[0].cell(CellRef::new(0, 0)).unwrap().style;
        assert_eq!(copy.styles.get(style).num_fmt, "0.00%");
        assert_eq!(
            book.sheets[0].cell(CellRef::new(0, 1)).unwrap().value,
            Value::Bool(true)
        );
        check(file, "xlsb", Value::Number(42.5));
        sheet.truncate(23);
        pkg.set("xl/worksheets/sheet1.bin", sheet);
        assert!(Workbook::open(pkg.save().unwrap(), "bad.xlsb", DateOrder::Dmy).is_err());
    }

    fn rec(id: u16, b: &[u8]) -> Vec<u8> {
        [
            id.to_le_bytes().as_slice(),
            &(b.len() as u16).to_le_bytes(),
            b,
        ]
        .concat()
    }
    #[test]
    fn excel_2_to_4_keep_local_formulas_formats_and_sizes_in_xlsx() {
        use crate::edit::Op;
        for (bof, formula_id) in [(9, 6), (0x209, 0x206), (0x409, 0x406)] {
            let two = bof == 9;
            let four = bof == 0x409;
            let header = |r, c, style| {
                if two { vec![r, 0, c, 0, 0, style, 0] } else { vec![r, 0, c, 0, style, 0] }
            };
            let number = |r, n: f64| {
                let mut v = header(r, 0, 0);
                v.extend(n.to_le_bytes());
                rec(if two { 3 } else { 0x203 }, &v)
            };
            let formula = |col, tokens: &[u8], cached: f64| {
                let mut v = header(0, col, 1);
                v.extend(cached.to_le_bytes());
                v.resize(16, 0);
                v.push(tokens.len() as u8);
                if !two { v.push(0); }
                v.extend(tokens);
                rec(formula_id, &v)
            };
            let mut file = rec(bof, &[0, 0, 16, 0, 0, 0]);
            file.extend(rec(0x22, &[1, 0]));
            for code in ["General", "0.00%", "yyyy-mm-dd"] {
                let mut fmt = if four { vec![0, 0] } else { Vec::new() };
                fmt.push(code.len() as u8);
                fmt.extend(code.as_bytes());
                file.extend(rec(if four { 0x41e } else { 0x1e }, &fmt));
            }
            if two {
                file.extend(rec(0x24, &[0, 1, 0, 18]));
                file.extend(rec(8, &[0, 0, 0, 0, 5, 0, 144, 1, 0, 0, 0, 0, 0]));
            } else {
                for index in 0..3 {
                    let mut xf = [0; 12];
                    xf[1] = index;
                    file.extend(rec(if four { 0x443 } else { 0x243 }, &xf));
                }
                file.extend(rec(0x7d, &[0, 0, 1, 0, 0, 18, 0, 0, 0, 0, 0, 0]));
                file.extend(rec(0x208, &[0, 0, 0, 0, 5, 0, 144, 1, 0, 0, 0, 0, 64, 1, 0, 0]));
            }
            file.extend(number(0, 0.25));
            file.extend(number(1, 0.5));
            let mut date = header(2, 0, 2);
            date.extend(1f64.to_le_bytes());
            file.extend(rec(if two { 3 } else { 0x203 }, &date));
            // SUM(A1:A2), ABS(A1) and the single-argument SUM shortcut.
            let area = [0x25, 0, 0xc0, 1, 0xc0, 0, 0];
            let mut sum = area.to_vec();
            sum.extend([0x22, 1, 4]);
            let mut abs = vec![0x44, 0, 0xc0, 0, 0x41, 24];
            if four { sum.push(0); abs.push(0); }
            let mut attr = area.to_vec();
            attr.extend([0x19, 0x10, 0]);
            if !two { attr.push(0); }
            file.extend(formula(1, &sum, 0.75));
            file.extend(formula(2, &abs, 0.25));
            file.extend(formula(3, &attr, 0.75));
            file.extend(formula(4, &[0x23, 0, 0], 98.));
            file.extend(formula(5, &[0x44, 0], 99.));
            file.extend(rec(10, &[]));
            let mut book = Workbook::open(file, "totals.xls", DateOrder::Dmy).unwrap();
            assert!(!book.writes_back());
            assert!(book.warnings.iter().any(|w| w.contains("2 unsupported formulas")));
            let copy = book.to_bytes(Format::Xlsx).unwrap();
            let mut saved = Workbook::open(copy, "totals.xlsx", DateOrder::Dmy).unwrap();
            assert!(saved.date1904);
            let date = saved.sheets[0].cell(CellRef::new(2, 0)).unwrap();
            assert_eq!(saved.styles.get(date.style).num_fmt, "yyyy-mm-dd");
            assert_eq!(date.value, Value::Number(1.));
            assert_eq!(saved.sheets[0].col_width(1), 18.);
            assert_eq!(saved.sheets[0].rows[&0].height, Some(20.));
            let style = saved.sheets[0].cell(CellRef::new(0, 1)).unwrap().style;
            assert_eq!(saved.styles.get(style).num_fmt, "0.00%");
            saved.apply(Op::SetCell {
                sheet: 0, at: CellRef::new(0, 0), input: "-0.125".into(),
            }).unwrap();
            for (i, n) in [0.375, 0.125, 0.375, 98., 99.].into_iter().enumerate() {
                let cell = saved.sheets[0].cell(CellRef::new(0, i as u32 + 1)).unwrap();
                assert_eq!(cell.formula.is_some(), i < 3, "BOF {bof:x} col {i}");
                assert_eq!(cell.value, Value::Number(n), "BOF {bof:x} col {i}");
            }
        }
    }

    #[test]
    fn biff5_live_formula_and_unsupported_cache() {
        let formula = |col, tokens: &[u8]| {
            let mut f = vec![0; 22];
            f[2] = col;
            f[6..14].copy_from_slice(&30f64.to_le_bytes());
            f[20] = tokens.len() as u8;
            f.extend_from_slice(tokens);
            rec(6, &f)
        };
        let wb = [
            rec(0x809, &[0, 5, 5, 0, 0, 0, 0, 0]),
            rec(0xe0, &[0, 0, 14, 0]),
            rec(0x85, &[40, 0, 0, 0, 0, 0, 5, b'S', b'a', b'l', b'e', b's']),
            rec(10, &[]),
            rec(0x809, &[0, 5, 16, 0, 0, 0, 0, 0]),
            rec(0x7d, &[0, 0, 0, 0, 0, 22, 0, 0, 0, 0]),
            rec(0x203, &[&[0; 6][..], &10f64.to_le_bytes()].concat()),
            rec(
                0x203,
                &[&[1, 0, 0, 0, 0, 0][..], &20f64.to_le_bytes()].concat(),
            ),
            formula(1, &[0x25, 0, 0xc0, 1, 0xc0, 0, 0, 0x22, 1, 4, 0]),
            formula(2, &[0x01]),
            rec(10, &[]),
        ]
        .concat();
        let mut book =
            Workbook::open(doc_cfb::build(&[("Book", &wb)]), "old.xls", DateOrder::Dmy).unwrap();
        let xlsx = book.to_bytes(Format::Xlsx).unwrap();
        let mut saved = Workbook::open(xlsx, "copy.xlsx", DateOrder::Dmy).unwrap();
        assert_eq!(saved.sheets[0].col_width(0), 22.);
        saved
            .apply(crate::edit::Op::SetCell {
                sheet: 0,
                at: CellRef::new(0, 0),
                input: "12".into(),
            })
            .unwrap();
        assert_eq!(
            saved.sheets[0].value(CellRef::new(0, 1)),
            Value::Number(32.)
        );
        assert_eq!(
            saved.sheets[0].value(CellRef::new(0, 2)),
            Value::Number(30.)
        );
    }
    #[test]
    fn old_excel() {
        for id in [9, 0x209, 0x409, 0x809] {
            let two = id == 9;
            let label = if two {
                vec![0, 0, 0, 0, 0, 0, 0, 4]
            } else {
                vec![0, 0, 0, 0, 0, 0, 4, 0]
            };
            let b = [
                rec(id, &[0, 5, 16, 0, 0, 0, 0, 0]),
                rec(
                    if two { 4 } else { 0x204 },
                    &[label, b"Caf\xe9".to_vec()].concat(),
                ),
                rec(10, &[]),
            ]
            .concat();
            check(b.clone(), "xls", Value::text("Café"));
            if id == 0x809 {
                let mut wb = [
                    rec(id, &[0, 5, 5, 0, 0, 0, 0, 0]),
                    rec(0x85, &[32, 0, 0, 0, 0, 0, 5, b'S', b'a', b'l', b'e', b's']),
                    rec(10, &[]),
                    b,
                ]
                .concat();
                check(doc_cfb::build(&[("Book", &wb)]), "xls", Value::text("Café"));
                wb[37] = 6;
                check(doc_cfb::build(&[("Book", &wb)]), "xls", Value::text("Café"));
            }
        }
    }
    #[test]
    fn old_formats() {
        check(
            b"ID;PExcel\r\nC;X1;Y1;K\"A;;B\"\r\nE\r\n".to_vec(),
            "slk",
            Value::text("A;B"),
        );
        check(
            b"TABLE\n0,1\n\"sample\"\nDATA\n0,0\n\"\"\n-1,0\nBOT\n0,12\nV\n-1,0\nEOD\n".to_vec(),
            "dif",
            Value::Number(12.),
        );
        check(
            [
                rec(0, &[6, 4]),
                rec(13, &[0, 0, 0, 0, 0, 42, 0]),
                rec(1, &[]),
            ]
            .concat(),
            "wk1",
            Value::Number(42.),
        );
        let mut d = vec![0; 65];
        d[0] = 3;
        d[4] = 2;
        d[8] = 65;
        d[10] = 5;
        d[32..36].copy_from_slice(b"Code");
        d[43] = b'C';
        d[48] = 4;
        d[64] = 13;
        d.extend(b"*1234 0035");
        let book = Workbook::open(d.clone(), "x.dbf", DateOrder::Dmy).unwrap();
        assert_eq!(
            book.sheets[0].cell(CellRef::new(1, 0)).unwrap().value,
            Value::text("0035")
        );
        check(d, "dbf", Value::text("Code"));
    }
    #[test]
    fn fails_closed() {
        for ext in ["xls", "wks", "dbf", "slk", "dif"] {
            assert!(
                Workbook::open(vec![9, 0, 255, 255, 0], &format!("x.{ext}"), DateOrder::Dmy)
                    .is_err()
            );
        }
        let b = [rec(0x809, &[0, 5, 5, 0]), rec(0x2f, &[0, 0])].concat();
        assert!(matches!(
            biff(&b, DateOrder::Dmy),
            Err(SheetError::Encrypted)
        ));
    }
}
