//! HTML and MHTML spreadsheets (e.g. `<html xmlns:x="urn:schemas-microsoft-com:office:excel">`
//! exports saved as `.xls`, `.xlt`, `.xlsx`, `.mht`, `.html`): read into the
//! workbook model with `colspan`/`rowspan` merges, inline and `<style>` CSS
//! formatting, numbers, dates, formulas and auto-sized columns.
//!
//! Because HTML is not a native spreadsheet package, saving writes an Excel
//! workbook (`.xlsx`); the app tells the user.

use std::collections::HashMap;
use std::sync::Arc;

use doc_encoding::{decode_detected, Encoding};

use crate::error::SheetError;
use crate::input::parse_date_time;
use crate::model::{Cell, ColInfo, Formula, Imported, RowInfo, Sheet, Workbook};
use crate::numfmt::DateOrder;
use crate::refs::{CellRef, Range, MAX_COLS, MAX_ROWS};
use crate::style::{CellStyle, ColorSpec, Edge, Fill, StyleTable, Theme, Underline};
use crate::value::{parse_number, CellError, Value};

const MAX_SPAN: u32 = 1024;
const MAX_STYLES: usize = 65_536;
const MAX_HTML_SHEETS: usize = 64;

/// Whether `bytes` start like an HTML or MHTML document.
pub fn looks_like_html_or_mhtml(bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return false;
    }
    let sample = &bytes[..bytes.len().min(8192)];
    let (decoded, _) = decode_detected(sample, Encoding::WINDOWS_1252);
    let text = decoded.text.trim_start_matches('\u{FEFF}').trim_start();
    let lower = text.to_ascii_lowercase();
    if is_mhtml_head(&lower) {
        return true;
    }
    looks_like_html_str(&lower)
}

/// Whether `bytes` carry explicit Microsoft Excel HTML/MHTML markers
/// (`urn:schemas-microsoft-com:office:excel`, `Excel.Sheet`, etc.).
pub fn is_excel_html(bytes: &[u8]) -> bool {
    let sample = &bytes[..bytes.len().min(16_384)];
    let (decoded, _) = decode_detected(sample, Encoding::WINDOWS_1252);
    let lower = decoded.text.to_ascii_lowercase();
    lower.contains("urn:schemas-microsoft-com:office:excel")
        || lower.contains("progid=excel.sheet")
        || lower.contains("progid=\"excel.sheet\"")
        || lower.contains("progid='excel.sheet'")
        || lower.contains("content=\"excel.sheet\"")
        || lower.contains("content='excel.sheet'")
        || lower.contains("<x:excelworkbook")
}

fn is_mhtml_head(lower: &str) -> bool {
    let has_mime = lower.starts_with("mime-version:")
        || lower.starts_with("from:")
        || lower.starts_with("content-type:")
        || lower.starts_with("subject:");
    has_mime && lower.contains("multipart/") && lower.contains("boundary")
}

fn looks_like_html_str(lower: &str) -> bool {
    if lower.starts_with("<!doctype html")
        || lower.starts_with("<html")
        || lower.starts_with("<head")
        || lower.starts_with("<body")
        || lower.starts_with("<table")
        || lower.starts_with("<meta")
        || lower.starts_with("<style")
    {
        return true;
    }
    if (lower.starts_with("<!--") || lower.starts_with("<?xml"))
        && (lower.contains("<html") || lower.contains("<table") || lower.contains("<body"))
    {
        return true;
    }
    // Some web portals emit a bare heading or div before `<table>`.
    lower.starts_with('<') && lower.contains("<table") && (lower.contains("<tr") || lower.contains("<td") || lower.contains("<th"))
}

/// Read an HTML or MHTML spreadsheet into a [`Workbook`].
pub fn read(bytes: &[u8], name: &str, date_order: DateOrder) -> Result<Workbook, SheetError> {
    let html_parts = extract_html_parts(bytes);
    if html_parts.is_empty() {
        return Err(SheetError::Corrupt("This HTML file has no spreadsheet tables.".into()));
    }

    let mut wb = Workbook {
        styles: StyleTable::new(vec![CellStyle::base()], Theme::default()),
        date_order,
        format: None,
        imported: Some(Imported::Html),
        ..Workbook::default()
    };
    wb.warnings.push(
        "This file is an HTML spreadsheet. It will be saved as an Excel workbook (.xlsx).".into(),
    );

    let fallback_stem = clean_sheet_name(
        std::path::Path::new(name)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("Sheet1"),
    );

    let mut total_cells: usize = 0;
    for (part_idx, (hint_name, html)) in html_parts.into_iter().take(MAX_HTML_SHEETS).enumerate() {
        let parsed = parse_html_part(&html, &mut wb, &mut total_cells)?;
        if parsed.sheets.is_empty() {
            continue;
        }
        for (i, mut sheet) in parsed.sheets.into_iter().enumerate() {
            let raw_name = if !sheet.name.is_empty() {
                sheet.name.clone()
            } else if let Some(ref h) = hint_name {
                if i == 0 { h.clone() } else { format!("{h} {}", i + 1) }
            } else if part_idx == 0 && i == 0 {
                fallback_stem.clone()
            } else {
                format!("Sheet{}", wb.sheets.len() + 1)
            };
            sheet.name = unique_sheet_name(&wb, &clean_sheet_name(&raw_name));
            sheet.modified = true;
            sheet.invalidate_used();
            wb.sheets.push(sheet);
            if wb.sheets.len() >= MAX_HTML_SHEETS {
                break;
            }
        }
        if wb.sheets.len() >= MAX_HTML_SHEETS {
            break;
        }
    }

    if wb.sheets.is_empty() {
        return Err(SheetError::Unsupported(
            "This HTML file has no spreadsheet tables DocHelper can open.".into(),
        ));
    }
    Ok(wb)
}

pub(crate) fn clean_sheet_name(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|c| !matches!(c, ':' | '\\' | '/' | '?' | '*' | '[' | ']'))
        .take(31)
        .collect();
    let trimmed = cleaned.trim_matches('\'').trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("history") {
        "Sheet1".into()
    } else {
        trimmed.to_owned()
    }
}

pub(crate) fn unique_sheet_name(wb: &Workbook, desired: &str) -> String {
    if wb.sheet_index(desired).is_none() {
        return desired.to_owned();
    }
    for n in 2..=999 {
        let suffix = format!(" ({n})");
        let base: String = desired.chars().take(31usize.saturating_sub(suffix.len())).collect();
        let candidate = format!("{base}{suffix}");
        if wb.sheet_index(&candidate).is_none() {
            return candidate;
        }
    }
    wb.unused_sheet_name("Sheet")
}

// ---------------------------------------------------------------------------
// Decoding & MHTML unwrapping.

fn decode_html_bytes(bytes: &[u8], header_charset: Option<&str>) -> String {
    // Check explicit charset header or `<meta charset="...">` first.
    if let Some(enc) = header_charset.and_then(encoding_from_name) {
        let stripped = strip_bom(bytes, enc);
        return enc.decode(stripped).text;
    }
    if let Some(enc) = sniff_meta_charset(bytes).and_then(encoding_from_name) {
        if !bytes.starts_with(&[0xFF, 0xFE]) && !bytes.starts_with(&[0xFE, 0xFF]) {
            let stripped = strip_bom(bytes, enc);
            return enc.decode(stripped).text;
        }
    }
    decode_detected(bytes, Encoding::WINDOWS_1252).0.text
}

fn strip_bom(bytes: &[u8], enc: Encoding) -> &[u8] {
    match enc {
        Encoding::Utf8 => bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes),
        Encoding::Utf16Le => bytes.strip_prefix(&[0xFF, 0xFE]).unwrap_or(bytes),
        Encoding::Utf16Be => bytes.strip_prefix(&[0xFE, 0xFF]).unwrap_or(bytes),
        _ => bytes,
    }
}

fn encoding_from_name(name: &str) -> Option<Encoding> {
    Encoding::from_label(name.trim().trim_matches(['"', '\'']))
}

fn sniff_meta_charset(bytes: &[u8]) -> Option<&str> {
    let head = std::str::from_utf8(&bytes[..bytes.len().min(4096)]).ok()?;
    let lower = head.to_ascii_lowercase();
    let idx = lower.find("charset=")?;
    let rest = &head[idx + "charset=".len()..];
    let rest = rest.trim_start_matches(['"', '\'', ' ']);
    let end = rest.find(|c: char| matches!(c, '"' | '\'' | ';' | '>' | ' ' | '\t' | '\r' | '\n')).unwrap_or(rest.len());
    let val = &rest[..end];
    (!val.is_empty()).then_some(val)
}

/// Extract `(optional_sheet_name, html_text)` parts from either plain HTML or
/// an MHTML (`multipart/related`) container.
fn extract_html_parts(bytes: &[u8]) -> Vec<(Option<String>, String)> {
    let head_len = bytes.len().min(8192);
    let head_str = String::from_utf8_lossy(&bytes[..head_len]);
    let head_lower = head_str.to_ascii_lowercase();
    if is_mhtml_head(&head_lower) {
        if let Some(parts) = unwrap_mhtml(bytes) {
            if !parts.is_empty() {
                return parts;
            }
        }
    }
    vec![(None, decode_html_bytes(bytes, None))]
}

fn unwrap_mhtml(bytes: &[u8]) -> Option<Vec<(Option<String>, String)>> {
    let (hdr_end, body_start) = find_header_split(bytes)?;
    let top_headers = String::from_utf8_lossy(&bytes[..hdr_end]);
    let boundary = extract_mime_param(&top_headers, "boundary")?;
    let delim = format!("--{boundary}");
    let delim_bytes = delim.as_bytes();
    let body = &bytes[body_start..];

    let mut positions = Vec::new();
    let mut i = 0;
    while i + delim_bytes.len() <= body.len() {
        if &body[i..i + delim_bytes.len()] == delim_bytes {
            positions.push(i);
            i += delim_bytes.len();
        } else {
            i += 1;
        }
    }
    if positions.len() < 2 {
        return None;
    }

    let mut html_parts = Vec::new();
    let mut sheet_names: Vec<String> = Vec::new();
    for pair in positions.windows(2) {
        let mut start = pair[0] + delim_bytes.len();
        if body.get(start..start + 2) == Some(b"--") {
            break;
        }
        if body.get(start) == Some(&b'\r') {
            start += 1;
        }
        if body.get(start) == Some(&b'\n') {
            start += 1;
        }
        let end = pair[1];
        if start >= end {
            continue;
        }
        let raw_part = &body[start..end];
        let Some((ph_end, pb_start)) = find_header_split(raw_part) else {
            continue;
        };
        let headers = String::from_utf8_lossy(&raw_part[..ph_end]);
        let ct = header_value(&headers, "content-type").unwrap_or_default().to_ascii_lowercase();
        if !ct.contains("text/html") && !ct.contains("application/xhtml") {
            continue;
        }
        let cte = header_value(&headers, "content-transfer-encoding").unwrap_or_default().to_ascii_lowercase();
        let charset = extract_mime_param(&headers, "charset");
        let loc = header_value(&headers, "content-location");
        let raw_body = &raw_part[pb_start..];
        let decoded_bytes = if cte.contains("quoted-printable") {
            decode_quoted_printable(raw_body)
        } else if cte.contains("base64") {
            decode_base64(raw_body)
        } else {
            raw_body.to_vec()
        };
        let html = decode_html_bytes(&decoded_bytes, charset.as_deref());
        // Excel's main frameset MHTML part lists `<x:Name>SheetName</x:Name>` without a `<table>`.
        let lower = html.to_ascii_lowercase();
        if !lower.contains("<table") {
            for n in extract_excel_sheet_names(&html) {
                sheet_names.push(n);
            }
            continue;
        }
        let hint = loc
            .as_deref()
            .and_then(|u| u.rsplit('/').next())
            .and_then(|f| f.split('.').next())
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("sheet001"))
            .map(str::to_owned);
        html_parts.push((hint, html));
    }

    for (idx, (hint, _)) in html_parts.iter_mut().enumerate() {
        if let Some(n) = sheet_names.get(idx) {
            *hint = Some(n.clone());
        }
    }
    Some(html_parts)
}

fn find_header_split(bytes: &[u8]) -> Option<(usize, usize)> {
    for i in 0..bytes.len().saturating_sub(1) {
        if bytes.get(i..i + 4) == Some(b"\r\n\r\n") {
            return Some((i, i + 4));
        }
        if bytes.get(i..i + 2) == Some(b"\n\n") {
            return Some((i, i + 2));
        }
    }
    None
}

fn header_value(headers: &str, name: &str) -> Option<String> {
    let mut cur_name: Option<String> = None;
    let mut cur_val = String::new();
    for line in headers.lines() {
        let line = line.trim_end_matches('\r');
        if line.starts_with([' ', '\t']) {
            if cur_name.is_some() {
                cur_val.push(' ');
                cur_val.push_str(line.trim());
            }
        } else {
            if cur_name.as_deref().is_some_and(|n| n.eq_ignore_ascii_case(name)) {
                return Some(cur_val);
            }
            if let Some((k, v)) = line.split_once(':') {
                cur_name = Some(k.trim().to_owned());
                cur_val = v.trim().to_owned();
            } else {
                cur_name = None;
                cur_val.clear();
            }
        }
    }
    if cur_name.as_deref().is_some_and(|n| n.eq_ignore_ascii_case(name)) {
        return Some(cur_val);
    }
    None
}

fn extract_mime_param(headers: &str, param: &str) -> Option<String> {
    let ct = header_value(headers, "content-type")?;
    let lower = ct.to_ascii_lowercase();
    let needle = format!("{param}=");
    let idx = lower.find(&needle)?;
    let rest = ct[idx + needle.len()..].trim_start();
    if let Some(q) = rest.strip_prefix('"') {
        let end = q.find('"').unwrap_or(q.len());
        Some(q[..end].to_owned())
    } else {
        let end = rest.find([';', ' ', '\t', '\r', '\n']).unwrap_or(rest.len());
        let v = &rest[..end];
        (!v.is_empty()).then(|| v.to_owned())
    }
}

fn decode_quoted_printable(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        if input[i] == b'=' {
            if input.get(i + 1..i + 3) == Some(b"\r\n") {
                i += 3;
                continue;
            }
            if input.get(i + 1) == Some(&b'\n') {
                i += 2;
                continue;
            }
            if let (Some(h), Some(l)) = (
                input.get(i + 1).and_then(|&b| hex_digit(b)),
                input.get(i + 2).and_then(|&b| hex_digit(b)),
            ) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        out.push(input[i]);
        i += 1;
    }
    out
}

fn hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn decode_base64(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits: u8 = 0;
    for &b in input {
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            _ => continue,
        };
        buf = (buf << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xFF) as u8);
        }
    }
    out
}

fn extract_excel_sheet_names(html: &str) -> Vec<String> {
    let mut names = Vec::new();
    let lower = html.to_ascii_lowercase();
    let mut pos = 0;
    while let Some(open) = lower[pos..].find("<x:name>") {
        let start = pos + open + "<x:name>".len();
        if let Some(close) = lower[start..].find("</x:name>") {
            let raw = decode_entities(html[start..start + close].trim());
            if !raw.is_empty() {
                names.push(raw);
            }
            pos = start + close + "</x:name>".len();
        } else {
            break;
        }
    }
    names
}

// ---------------------------------------------------------------------------
// HTML tokenizer and table builder.

struct ParsedPart {
    sheets: Vec<Sheet>,
}

#[derive(Clone, Default)]
struct CssRules {
    by_tag: HashMap<String, Vec<(String, String)>>,
    by_class: HashMap<String, Vec<(String, String)>>,
    by_tag_class: HashMap<(String, String), Vec<(String, String)>>,
}

impl CssRules {
    fn parse_stylesheet(&mut self, css: &str) {
        // Strip CSS /* ... */ comments.
        let mut clean = String::with_capacity(css.len());
        let bytes = css.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes.get(i..i + 2) == Some(b"/*") {
                if let Some(end) = css[i + 2..].find("*/") {
                    i += 2 + end + 2;
                    continue;
                }
                break;
            }
            let ch = css[i..].chars().next().unwrap_or(' ');
            clean.push(ch);
            i += ch.len_utf8();
        }
        let mut rest = clean.as_str();
        while let Some(open) = rest.find('{') {
            let selectors = rest[..open].trim();
            rest = &rest[open + 1..];
            let Some(close) = rest.find('}') else { break };
            let body = &rest[..close];
            rest = &rest[close + 1..];
            if selectors.starts_with('@') {
                continue;
            }
            let decls = parse_css_declarations(body);
            if decls.is_empty() {
                continue;
            }
            for raw_sel in selectors.split(',') {
                let sel = raw_sel.trim().to_ascii_lowercase();
                if sel.is_empty() || sel.contains([' ', '>', '+', '~', ':']) {
                    continue;
                }
                if let Some(cls) = sel.strip_prefix('.') {
                    self.by_class.entry(cls.to_owned()).or_default().extend(decls.clone());
                } else if let Some((tag, cls)) = sel.split_once('.') {
                    self.by_tag_class
                        .entry((tag.to_owned(), cls.to_owned()))
                        .or_default()
                        .extend(decls.clone());
                } else {
                    self.by_tag.entry(sel).or_default().extend(decls.clone());
                }
            }
        }
    }
}

fn parse_css_declarations(style: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for part in style.split(';') {
        let Some((k, v)) = part.split_once(':') else { continue };
        let key = k.trim().to_ascii_lowercase();
        let val = v.trim().trim_end_matches("!important").trim();
        if !key.is_empty() && !val.is_empty() {
            out.push((key, val.to_owned()));
        }
    }
    out
}

enum Token<'a> {
    Start { name: String, attrs: Vec<(String, String)>, self_closing: bool },
    End(String),
    Text(&'a str),
}

struct Tokenizer<'a> {
    src: &'a str,
    pos: usize,
}

impl<'a> Tokenizer<'a> {
    fn new(src: &'a str) -> Self {
        Self { src, pos: 0 }
    }

    fn next_token(&mut self) -> Option<Token<'a>> {
        let bytes = self.src.as_bytes();
        while self.pos < bytes.len() {
            if bytes[self.pos] != b'<' {
                let start = self.pos;
                while self.pos < bytes.len() && bytes[self.pos] != b'<' {
                    self.pos += 1;
                }
                return Some(Token::Text(&self.src[start..self.pos]));
            }
            // Comments: <!-- ... -->
            if self.src[self.pos..].starts_with("<!--") {
                if let Some(end) = self.src[self.pos + 4..].find("-->") {
                    self.pos += 4 + end + 3;
                } else {
                    self.pos = bytes.len();
                }
                continue;
            }
            // CDATA: <![CDATA[ ... ]]>
            if self.src[self.pos..].starts_with("<![CDATA[") {
                let start = self.pos + 9;
                if let Some(end) = self.src[start..].find("]]>") {
                    self.pos = start + end + 3;
                    return Some(Token::Text(&self.src[start..start + end]));
                }
                self.pos = bytes.len();
                return Some(Token::Text(&self.src[start..]));
            }
            // DOCTYPE / XML PI / declarations: <!...> or <?...>
            if matches!(bytes.get(self.pos + 1), Some(b'!') | Some(b'?')) {
                if let Some(end) = self.src[self.pos + 2..].find('>') {
                    self.pos += 2 + end + 1;
                } else {
                    self.pos = bytes.len();
                }
                continue;
            }
            // End tag: </name ...>
            if bytes.get(self.pos + 1) == Some(&b'/') {
                let mut i = self.pos + 2;
                while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                let name_start = i;
                while i < bytes.len() && is_tag_name_byte(bytes[i]) {
                    i += 1;
                }
                let name = self.src[name_start..i].to_ascii_lowercase();
                if let Some(gt) = self.src[i..].find('>') {
                    self.pos = i + gt + 1;
                } else {
                    self.pos = bytes.len();
                }
                if !name.is_empty() {
                    return Some(Token::End(name));
                }
                continue;
            }
            // Start tag: <name attrs...>
            if bytes.get(self.pos + 1).is_some_and(|&b| b.is_ascii_alphabetic()) {
                let mut i = self.pos + 1;
                let name_start = i;
                while i < bytes.len() && is_tag_name_byte(bytes[i]) {
                    i += 1;
                }
                let name = self.src[name_start..i].to_ascii_lowercase();
                let (attrs, self_closing, next_pos) = parse_tag_attrs(self.src, i);
                self.pos = next_pos;
                return Some(Token::Start { name, attrs, self_closing });
            }
            // Stray '<' treated as literal text.
            let start = self.pos;
            self.pos += 1;
            return Some(Token::Text(&self.src[start..self.pos]));
        }
        None
    }

    /// Consume raw text up to `</tag>` (case-insensitive) and return it.
    fn read_raw_until(&mut self, tag: &str) -> &'a str {
        let start = self.pos;
        let close = format!("</{tag}");
        let bytes = self.src.as_bytes();
        let needle = close.as_bytes();
        let mut i = self.pos;
        while i + needle.len() <= bytes.len() {
            if bytes[i] == b'<' && bytes[i..i + needle.len()].eq_ignore_ascii_case(needle) {
                let after = i + needle.len();
                if matches!(bytes.get(after), Some(b'>') | Some(b' ') | Some(b'\t') | Some(b'\r') | Some(b'\n') | None) {
                    let content = &self.src[start..i];
                    if let Some(gt) = self.src[after..].find('>') {
                        self.pos = after + gt + 1;
                    } else {
                        self.pos = bytes.len();
                    }
                    return content;
                }
            }
            i += 1;
        }
        self.pos = bytes.len();
        &self.src[start..]
    }
}

fn is_tag_name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':')
}

fn parse_tag_attrs(src: &str, mut i: usize) -> (Vec<(String, String)>, bool, usize) {
    let bytes = src.as_bytes();
    let mut attrs = Vec::new();
    let mut self_closing = false;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        if bytes[i] == b'>' {
            i += 1;
            break;
        }
        if bytes[i] == b'/' {
            self_closing = true;
            i += 1;
            continue;
        }
        let name_start = i;
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() && !matches!(bytes[i], b'=' | b'>' | b'/') {
            i += 1;
        }
        if i == name_start {
            i += 1;
            continue;
        }
        let key = src[name_start..i].to_ascii_lowercase();
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let val = if bytes.get(i) == Some(&b'=') {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if matches!(bytes.get(i), Some(b'"') | Some(b'\'')) {
                let q = bytes[i];
                i += 1;
                let vstart = i;
                while i < bytes.len() && bytes[i] != q {
                    i += 1;
                }
                let raw = &src[vstart..i];
                if i < bytes.len() {
                    i += 1;
                }
                decode_entities(raw)
            } else {
                let vstart = i;
                while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                    i += 1;
                }
                decode_entities(&src[vstart..i])
            }
        } else {
            String::new()
        };
        if attrs.len() < 64 {
            attrs.push((key, val));
        }
    }
    (attrs, self_closing, i)
}

fn attr<'a>(attrs: &'a [(String, String)], name: &str) -> Option<&'a str> {
    attrs.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
}

struct OpenCell {
    row: u32,
    col: u32,
    colspan: u32,
    rowspan: u32,
    style: CellStyle,
    force_text: bool,
    x_num: Option<f64>,
    x_fmla: Option<String>,
    text: String,
    inline_bold: usize,
    inline_italic: usize,
    inline_underline: usize,
    inline_strike: usize,
    saw_bold_text: bool,
    saw_italic_text: bool,
    saw_underline_text: bool,
    saw_strike_text: bool,
    saw_plain_text: bool,
}

fn parse_html_part(html: &str, wb: &mut Workbook, total_cells: &mut usize) -> Result<ParsedPart, SheetError> {
    let mut css = CssRules::default();
    let mut sheet = Sheet::new("");
    let mut title_name: Option<String> = None;
    let mut excel_name: Option<String> = None;

    let mut table_depth: usize = 0;
    let mut table_has_border = false;
    let mut cur_row: u32 = 0;
    let mut row_open = false;
    let mut row_had_cells = false;
    let mut cur_col: u32 = 0;
    let mut table_count: usize = 0;
    // Active multi-row spans: (end_row_inclusive, col_start, col_end_inclusive).
    let mut active_spans: Vec<(u32, u32, u32)> = Vec::new();
    let mut col_max_chars: HashMap<u32, usize> = HashMap::new();
    let mut open_cell: Option<OpenCell> = None;
    let mut row_style: Option<CellStyle> = None;
    let mut style_cache: HashMap<CellStyle, u32> = HashMap::new();
    let mut caption_buf: Option<String> = None;

    let options = wb.format_options();
    let limits = wb.limits;

    let flush_cell = |cell_opt: &mut Option<OpenCell>,
                          sheet: &mut Sheet,
                          wb: &mut Workbook,
                          total_cells: &mut usize,
                          col_max_chars: &mut HashMap<u32, usize>,
                          style_cache: &mut HashMap<CellStyle, u32>|
     -> Result<(), SheetError> {
        let Some(mut oc) = cell_opt.take() else { return Ok(()) };
        if oc.row >= MAX_ROWS || oc.col >= MAX_COLS {
            return Ok(());
        }
        // Apply inline-tag formatting if the cell's text was wrapped in `<b>`/`<i>`/etc.
        if oc.saw_bold_text && !oc.saw_plain_text {
            oc.style.font.bold = true;
        }
        if oc.saw_italic_text && !oc.saw_plain_text {
            oc.style.font.italic = true;
        }
        if oc.saw_underline_text && !oc.saw_plain_text {
            oc.style.font.underline = Underline::Single;
        }
        if oc.saw_strike_text && !oc.saw_plain_text {
            oc.style.font.strike = true;
        }

        let cleaned = normalize_cell_text(&oc.text);
        if cleaned.contains('\n') {
            oc.style.align.wrap = true;
        }

        let mut formula: Option<Box<Formula>> = None;
        if let Some(f) = oc.x_fmla {
            let trimmed = f.trim();
            if let Some(body) = trimmed.strip_prefix('=') {
                if !body.trim().is_empty() {
                    formula = Some(Box::new(Formula::new(body)));
                }
            }
        }

        let value = if let Some(num) = oc.x_num {
            if num.is_finite() { Value::Number(num) } else { Value::Text(Arc::from(cleaned.as_str())) }
        } else if cleaned.is_empty() {
            Value::Empty
        } else if oc.force_text {
            Value::Text(Arc::from(cleaned.as_str()))
        } else {
            parse_html_value(&cleaned, &mut oc.style, &options)
        };

        let style_id = intern_capped(&mut wb.styles, style_cache, oc.style);
        let at = CellRef::new(oc.row, oc.col);
        let cell = Cell { value, formula, style: style_id, extra: None };
        let keep = !cell.is_blank() || oc.colspan > 1 || oc.rowspan > 1;
        if keep {
            *total_cells += 1;
            if *total_cells > limits.max_cells {
                return Err(SheetError::TooLarge(
                    "This spreadsheet has more cells than this app can hold.".into(),
                ));
            }
            // Track column width from unmerged (single-column) cells so banner titles don't distort column A.
            if oc.colspan == 1 && !cleaned.is_empty() {
                let longest_line = cleaned.lines().map(|l| l.chars().count()).max().unwrap_or(0);
                let entry = col_max_chars.entry(oc.col).or_insert(0);
                if longest_line > *entry {
                    *entry = longest_line;
                }
            }
            // Increase row height for larger fonts or multi-line content.
            let lines = cleaned.lines().count().max(1);
            let font_pt = wb.styles.get(style_id).font.size as f64 / 100.0;
            let needed_h = (font_pt * 1.45 * lines as f64).clamp(15.0, 200.0);
            if needed_h > 17.5 {
                let info = sheet.rows.entry(oc.row).or_insert_with(RowInfo::default);
                if info.height.unwrap_or(15.0) < needed_h {
                    info.height = Some(needed_h);
                    info.custom_height = true;
                }
            }
            sheet.set(at, cell);
            // Merged region: register merge and copy border/fill style to covered cells so borders draw completely.
            if oc.colspan > 1 || oc.rowspan > 1 {
                let end_r = oc.row.saturating_add(oc.rowspan - 1).min(MAX_ROWS - 1);
                let end_c = oc.col.saturating_add(oc.colspan - 1).min(MAX_COLS - 1);
                sheet.merges.push(Range::new(at, CellRef::new(end_r, end_c)));
                if style_id != 0 {
                    for rr in oc.row..=end_r {
                        for cc in oc.col..=end_c {
                            if rr == oc.row && cc == oc.col {
                                continue;
                            }
                            if sheet.cell(CellRef::new(rr, cc)).is_none() {
                                sheet.set(
                                    CellRef::new(rr, cc),
                                    Cell { value: Value::Empty, formula: None, style: style_id, extra: None },
                                );
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    };

    let mut tok = Tokenizer::new(html);
    while let Some(token) = tok.next_token() {
        match token {
            Token::Start { name, attrs, self_closing } => {
                match name.as_str() {
                    "style" if !self_closing => {
                        let raw = tok.read_raw_until("style");
                        css.parse_stylesheet(raw);
                    }
                    "script" | "noscript" | "template" | "svg" if !self_closing => {
                        let _ = tok.read_raw_until(&name);
                    }
                    "title" if !self_closing => {
                        let raw = tok.read_raw_until("title");
                        let t = decode_entities(raw.trim());
                        if !t.is_empty() && title_name.is_none() {
                            title_name = Some(t);
                        }
                    }
                    "x:name" if !self_closing => {
                        let raw = tok.read_raw_until("x:name");
                        let t = decode_entities(raw.trim());
                        if !t.is_empty() && excel_name.is_none() {
                            excel_name = Some(t);
                        }
                    }
                    "table" => {
                        table_depth += 1;
                        if table_depth == 1 {
                            if table_count > 0 && cur_row > 0 {
                                // Separate stacked tables with one blank row.
                                cur_row = cur_row.saturating_add(1);
                                active_spans.clear();
                            }
                            table_count += 1;
                            table_has_border = attr(&attrs, "border")
                                .is_some_and(|v| v != "0" && !v.eq_ignore_ascii_case("none"));
                        }
                    }
                    "caption" if table_depth == 1 && !self_closing => {
                        caption_buf = Some(String::new());
                    }
                    "tr" if table_depth == 1 => {
                        flush_cell(&mut open_cell, &mut sheet, wb, total_cells, &mut col_max_chars, &mut style_cache)?;
                        if row_open && row_had_cells {
                            cur_row = cur_row.saturating_add(1);
                        }
                        row_open = true;
                        row_had_cells = false;
                        cur_col = 0;
                        active_spans.retain(|&(end_r, _, _)| end_r >= cur_row);
                        let mut rs = CellStyle::base();
                        apply_element_style(&mut rs, "tr", &attrs, &css, false);
                        row_style = (rs != CellStyle::base()).then_some(rs);
                    }
                    "td" | "th" if table_depth == 1 => {
                        flush_cell(&mut open_cell, &mut sheet, wb, total_cells, &mut col_max_chars, &mut style_cache)?;
                        if !row_open {
                            row_open = true;
                            cur_col = 0;
                            active_spans.retain(|&(end_r, _, _)| end_r >= cur_row);
                        }
                        // Skip columns occupied by active rowspans from earlier rows.
                        while is_occupied(&active_spans, cur_col) && cur_col < MAX_COLS {
                            cur_col += 1;
                        }
                        let is_header = name == "th";
                        let colspan = parse_span(attr(&attrs, "colspan"));
                        let rowspan = parse_span(attr(&attrs, "rowspan"));

                        let mut style = row_style.clone().unwrap_or_else(CellStyle::base);
                        if is_header {
                            style.font.bold = true;
                            style.align.horizontal = "center".into();
                        }
                        if table_has_border {
                            let edge = Some(Edge { style: "thin".into(), color: None });
                            style.border.left = edge.clone();
                            style.border.right = edge.clone();
                            style.border.top = edge.clone();
                            style.border.bottom = edge;
                        }
                        let force_text = apply_element_style(&mut style, &name, &attrs, &css, is_header)
                            || attr(&attrs, "x:str").is_some();
                        let x_num = attr(&attrs, "x:num").and_then(|v| v.trim().parse::<f64>().ok());
                        let x_fmla = attr(&attrs, "x:fmla").map(str::to_owned);

                        if rowspan > 1 {
                            let end_r = cur_row.saturating_add(rowspan - 1);
                            let end_c = cur_col.saturating_add(colspan - 1);
                            active_spans.push((end_r, cur_col, end_c));
                        }
                        let cell_col = cur_col;
                        cur_col = cur_col.saturating_add(colspan);
                        row_had_cells = true;

                        open_cell = Some(OpenCell {
                            row: cur_row,
                            col: cell_col,
                            colspan,
                            rowspan,
                            style,
                            force_text,
                            x_num,
                            x_fmla,
                            text: String::new(),
                            inline_bold: 0,
                            inline_italic: 0,
                            inline_underline: 0,
                            inline_strike: 0,
                            saw_bold_text: false,
                            saw_italic_text: false,
                            saw_underline_text: false,
                            saw_strike_text: false,
                            saw_plain_text: false,
                        });
                        if self_closing {
                            flush_cell(&mut open_cell, &mut sheet, wb, total_cells, &mut col_max_chars, &mut style_cache)?;
                        }
                    }
                    "br" => {
                        if let Some(oc) = &mut open_cell {
                            oc.text.push('\n');
                        }
                    }
                    "p" | "div" | "li" if open_cell.is_some() => {
                        if let Some(oc) = &mut open_cell {
                            if !oc.text.trim().is_empty() && !oc.text.ends_with('\n') {
                                oc.text.push('\n');
                            }
                        }
                    }
                    "b" | "strong" if !self_closing => {
                        if let Some(oc) = &mut open_cell {
                            oc.inline_bold += 1;
                        }
                    }
                    "i" | "em" if !self_closing => {
                        if let Some(oc) = &mut open_cell {
                            oc.inline_italic += 1;
                        }
                    }
                    "u" if !self_closing => {
                        if let Some(oc) = &mut open_cell {
                            oc.inline_underline += 1;
                        }
                    }
                    "s" | "del" | "strike" if !self_closing => {
                        if let Some(oc) = &mut open_cell {
                            oc.inline_strike += 1;
                        }
                    }
                    "font" | "span" if open_cell.is_some() => {
                        if let Some(oc) = &mut open_cell {
                            if oc.text.trim().is_empty() {
                                apply_element_style(&mut oc.style, &name, &attrs, &css, false);
                            }
                        }
                    }
                    _ => {}
                }
            }
            Token::End(name) => match name.as_str() {
                "table" => {
                    if table_depth == 1 {
                        flush_cell(&mut open_cell, &mut sheet, wb, total_cells, &mut col_max_chars, &mut style_cache)?;
                        if row_open && row_had_cells {
                            cur_row = cur_row.saturating_add(1);
                        }
                        row_open = false;
                        row_had_cells = false;
                        row_style = None;
                        table_has_border = false;
                        active_spans.clear();
                    }
                    table_depth = table_depth.saturating_sub(1);
                }
                "caption" if table_depth == 1 => {
                    if let Some(cap) = caption_buf.take() {
                        let t = normalize_cell_text(&cap);
                        if !t.is_empty() && title_name.is_none() {
                            title_name = Some(t);
                        }
                    }
                }
                "tr" if table_depth == 1 => {
                    flush_cell(&mut open_cell, &mut sheet, wb, total_cells, &mut col_max_chars, &mut style_cache)?;
                    if row_open && row_had_cells {
                        cur_row = cur_row.saturating_add(1);
                    }
                    row_open = false;
                    row_had_cells = false;
                    row_style = None;
                }
                "td" | "th" if table_depth == 1 => {
                    flush_cell(&mut open_cell, &mut sheet, wb, total_cells, &mut col_max_chars, &mut style_cache)?;
                }
                "b" | "strong" => {
                    if let Some(oc) = &mut open_cell {
                        oc.inline_bold = oc.inline_bold.saturating_sub(1);
                    }
                }
                "i" | "em" => {
                    if let Some(oc) = &mut open_cell {
                        oc.inline_italic = oc.inline_italic.saturating_sub(1);
                    }
                }
                "u" => {
                    if let Some(oc) = &mut open_cell {
                        oc.inline_underline = oc.inline_underline.saturating_sub(1);
                    }
                }
                "s" | "del" | "strike" => {
                    if let Some(oc) = &mut open_cell {
                        oc.inline_strike = oc.inline_strike.saturating_sub(1);
                    }
                }
                _ => {}
            },
            Token::Text(raw) => {
                if let Some(cap) = &mut caption_buf {
                    cap.push_str(&decode_entities(raw));
                } else if let Some(oc) = &mut open_cell {
                    let decoded = decode_entities(raw);
                    if !decoded.trim().is_empty() {
                        if oc.inline_bold > 0 {
                            oc.saw_bold_text = true;
                        }
                        if oc.inline_italic > 0 {
                            oc.saw_italic_text = true;
                        }
                        if oc.inline_underline > 0 {
                            oc.saw_underline_text = true;
                        }
                        if oc.inline_strike > 0 {
                            oc.saw_strike_text = true;
                        }
                        if oc.inline_bold == 0 && oc.inline_italic == 0 && oc.inline_underline == 0 && oc.inline_strike == 0 {
                            oc.saw_plain_text = true;
                        }
                    }
                    oc.text.push_str(&decoded);
                }
            }
        }
    }
    flush_cell(&mut open_cell, &mut sheet, wb, total_cells, &mut col_max_chars, &mut style_cache)?;

    // Auto-size columns from observed cell widths so real reports are immediately readable.
    for (col, chars) in col_max_chars {
        let width = (chars as f64 + 3.0).clamp(8.43, 52.0);
        sheet.cols.insert(
            col,
            ColInfo {
                width: Some(width),
                hidden: false,
                style: None,
                custom_width: true,
                extra: Vec::new(),
            },
        );
    }

    if sheet.cells.is_empty() && sheet.merges.is_empty() {
        return Ok(ParsedPart { sheets: Vec::new() });
    }
    sheet.name = excel_name.or(title_name).unwrap_or_default();
    Ok(ParsedPart { sheets: vec![sheet] })
}

fn intern_capped(table: &mut StyleTable, cache: &mut HashMap<CellStyle, u32>, style: CellStyle) -> u32 {
    if let Some(&id) = cache.get(&style) {
        return id;
    }
    if table.len() >= MAX_STYLES {
        return 0;
    }
    let id = table.intern(style.clone());
    cache.insert(style, id);
    id
}

fn is_occupied(spans: &[(u32, u32, u32)], col: u32) -> bool {
    spans.iter().any(|&(_, c0, c1)| col >= c0 && col <= c1)
}

fn parse_span(val: Option<&str>) -> u32 {
    val.and_then(|v| v.trim().parse::<u32>().ok()).unwrap_or(1).clamp(1, MAX_SPAN)
}

fn normalize_cell_text(raw: &str) -> String {
    let mut lines = Vec::new();
    for line in raw.split('\n') {
        let mut out = String::new();
        let mut prev_space = false;
        for ch in line.chars() {
            if ch == '\u{00A0}' || ch.is_ascii_whitespace() {
                if !out.is_empty() && !prev_space {
                    out.push(' ');
                    prev_space = true;
                }
            } else {
                out.push(ch);
                prev_space = false;
            }
        }
        let trimmed = out.trim_end();
        lines.push(trimmed.to_owned());
    }
    // Trim leading/trailing blank lines.
    while lines.first().is_some_and(|l| l.is_empty()) {
        lines.remove(0);
    }
    while lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    lines.join("\n")
}

fn parse_html_value(text: &str, style: &mut CellStyle, options: &crate::numfmt::FormatOptions) -> Value {
    match text.to_ascii_uppercase().as_str() {
        "TRUE" => return Value::Bool(true),
        "FALSE" => return Value::Bool(false),
        _ => {}
    }
    if let Some(e) = CellError::parse(text) {
        return Value::Error(e);
    }
    // Keep leading-zero codes (PIN codes, IDs, phone numbers like "00123") as text.
    if !has_leading_zero_code(text) {
        if let Some(n) = parse_number(text) {
            if text.contains('%') && style.num_fmt == "General" {
                style.num_fmt = "0%".into();
            }
            return Value::Number(n);
        }
        if let Some((serial, fmt)) = parse_date_time(text, options.date_order, options.date1904) {
            if style.num_fmt == "General" {
                style.num_fmt = fmt;
            }
            return Value::Number(serial);
        }
    }
    Value::Text(Arc::from(text))
}

fn has_leading_zero_code(s: &str) -> bool {
    let t = s.trim();
    let bytes = t.as_bytes();
    // "00123", "09", "+0012" are codes; "0", "0.5", "0%", "-0.5" are numbers.
    bytes.len() >= 2 && bytes[0] == b'0' && bytes[1].is_ascii_digit()
}

// ---------------------------------------------------------------------------
// CSS & HTML attribute styling.

/// Apply `<style>` rules, legacy HTML attributes and inline `style="..."` to
/// `style`. Returns true when `mso-number-format` forces text (`@`).
fn apply_element_style(
    style: &mut CellStyle,
    tag: &str,
    attrs: &[(String, String)],
    css: &CssRules,
    _is_header: bool,
) -> bool {
    let mut force_text = false;
    // 1. Tag CSS rule.
    if let Some(decls) = css.by_tag.get(tag) {
        for (k, v) in decls {
            if apply_css_prop(style, k, v) {
                force_text = true;
            }
        }
    }
    // 2. Class CSS rules.
    if let Some(classes) = attr(attrs, "class") {
        for cls in classes.split_whitespace() {
            let low = cls.to_ascii_lowercase();
            if let Some(decls) = css.by_class.get(&low) {
                for (k, v) in decls {
                    if apply_css_prop(style, k, v) {
                        force_text = true;
                    }
                }
            }
            if let Some(decls) = css.by_tag_class.get(&(tag.to_owned(), low)) {
                for (k, v) in decls {
                    if apply_css_prop(style, k, v) {
                        force_text = true;
                    }
                }
            }
        }
    }
    // 3. Legacy HTML attributes (`bgcolor`, `align`, `valign`, `color`, `face`).
    if let Some(bg) = attr(attrs, "bgcolor").and_then(parse_css_color) {
        style.fill = Fill::solid(bg);
    }
    if let Some(col) = attr(attrs, "color").and_then(parse_css_color) {
        style.font.color = Some(col);
    }
    if let Some(face) = attr(attrs, "face") {
        if let Some(first) = face.split(',').next().map(|s| s.trim().trim_matches(['"', '\''])).filter(|s| !s.is_empty()) {
            style.font.name = first.to_owned();
        }
    }
    if let Some(al) = attr(attrs, "align") {
        apply_css_prop(style, "text-align", al);
    }
    if let Some(val) = attr(attrs, "valign") {
        apply_css_prop(style, "vertical-align", val);
    }
    // 4. Inline `style="..."` wins over everything else.
    if let Some(inline) = attr(attrs, "style") {
        for (k, v) in parse_css_declarations(inline) {
            if apply_css_prop(style, &k, &v) {
                force_text = true;
            }
        }
    }
    force_text
}

fn apply_css_prop(style: &mut CellStyle, key: &str, value: &str) -> bool {
    let low = value.trim().to_ascii_lowercase();
    match key {
        "font-weight" => {
            if low == "bold" || low == "bolder" || low.parse::<u32>().is_ok_and(|n| n >= 600) {
                style.font.bold = true;
            } else if low == "normal" || low == "lighter" || low.parse::<u32>().is_ok_and(|n| n < 600) {
                style.font.bold = false;
            }
        }
        "font-style" => {
            style.font.italic = low == "italic" || low == "oblique";
        }
        "text-decoration" | "text-decoration-line" => {
            if low.contains("underline") {
                style.font.underline = Underline::Single;
            }
            if low.contains("line-through") {
                style.font.strike = true;
            }
            if low == "none" {
                style.font.underline = Underline::None;
                style.font.strike = false;
            }
        }
        "font-size" => {
            if let Some(pt) = parse_css_font_size_pt(&low) {
                style.font.size = (pt * 100.0).round().clamp(600.0, 7200.0) as u32;
            }
        }
        "font-family" => {
            if let Some(first) = value
                .split(',')
                .next()
                .map(|s| s.trim().trim_matches(['"', '\'']))
                .filter(|s| !s.is_empty() && !matches!(s.to_ascii_lowercase().as_str(), "sans-serif" | "serif" | "monospace"))
            {
                style.font.name = first.to_owned();
            }
        }
        "color" => {
            if let Some(c) = parse_css_color(value) {
                style.font.color = Some(c);
            }
        }
        "background" | "background-color" => {
            if low == "none" || low == "transparent" {
                style.fill = Fill::none();
            } else if let Some(c) = parse_css_color(value).or_else(|| find_color_in_shorthand(value)) {
                style.fill = Fill::solid(c);
            }
        }
        "border" => {
            let edge = parse_css_border(value);
            style.border.left = edge.clone();
            style.border.right = edge.clone();
            style.border.top = edge.clone();
            style.border.bottom = edge;
        }
        "border-left" => style.border.left = parse_css_border(value),
        "border-right" => style.border.right = parse_css_border(value),
        "border-top" => style.border.top = parse_css_border(value),
        "border-bottom" => style.border.bottom = parse_css_border(value),
        "text-align" => {
            style.align.horizontal = match low.as_str() {
                "left" | "start" => "left",
                "center" => "center",
                "right" | "end" => "right",
                "justify" => "justify",
                _ => "",
            }
            .into();
        }
        "vertical-align" => {
            style.align.vertical = match low.as_str() {
                "top" => "top",
                "middle" | "center" => "center",
                "bottom" => "bottom",
                _ => "",
            }
            .into();
        }
        "white-space" => {
            if low == "normal" || low == "pre-wrap" || low == "pre-line" {
                style.align.wrap = true;
            }
        }
        "mso-number-format" => {
            let unquoted = value.trim().trim_matches(['"', '\'']).replace("\\@", "@");
            if unquoted == "@" {
                style.num_fmt = "@".into();
                return true;
            } else if !unquoted.is_empty() && !unquoted.eq_ignore_ascii_case("general") {
                style.num_fmt = unquoted;
            }
        }
        _ => {}
    }
    false
}

fn parse_css_font_size_pt(low: &str) -> Option<f64> {
    if let Some(n) = low.strip_suffix("pt").and_then(|s| s.trim().parse::<f64>().ok()) {
        return n.is_finite().then_some(n);
    }
    if let Some(n) = low.strip_suffix("px").and_then(|s| s.trim().parse::<f64>().ok()) {
        return n.is_finite().then_some(n * 0.75);
    }
    if let Some(n) = low.strip_suffix("em").and_then(|s| s.trim().parse::<f64>().ok()) {
        return n.is_finite().then_some(n * 11.0);
    }
    if let Some(n) = low.strip_suffix('%').and_then(|s| s.trim().parse::<f64>().ok()) {
        return n.is_finite().then_some(n * 0.11);
    }
    None
}

fn parse_css_border(value: &str) -> Option<Edge> {
    let low = value.trim().to_ascii_lowercase();
    if low == "none" || low == "0" || low == "0px" || low.contains(" none") || low.starts_with("none ") {
        return None;
    }
    let mut style = "thin";
    let mut color = None;
    for tok in value.split_whitespace() {
        let t = tok.to_ascii_lowercase();
        match t.as_str() {
            "dashed" => style = "dashed",
            "dotted" => style = "dotted",
            "double" => style = "double",
            "medium" => style = "medium",
            "thick" => style = "thick",
            "thin" | "solid" | "groove" | "ridge" | "inset" | "outset" => {}
            _ => {
                if let Some(px) = t.strip_suffix("px").and_then(|n| n.parse::<f64>().ok()) {
                    if px <= 0.0 {
                        return None;
                    } else if px >= 3.0 {
                        style = "thick";
                    } else if px >= 2.0 {
                        style = "medium";
                    }
                } else if let Some(pt) = t.strip_suffix("pt").and_then(|n| n.parse::<f64>().ok()) {
                    if pt <= 0.0 {
                        return None;
                    } else if pt >= 2.25 {
                        style = "thick";
                    } else if pt >= 1.5 {
                        style = "medium";
                    }
                } else if color.is_none() {
                    color = parse_css_color(tok);
                }
            }
        }
    }
    // Check rgb(...) which contains spaces.
    if color.is_none() {
        color = find_color_in_shorthand(value);
    }
    Some(Edge { style: style.into(), color })
}

fn find_color_in_shorthand(value: &str) -> Option<ColorSpec> {
    let low = value.to_ascii_lowercase();
    if let Some(i) = low.find("rgb(").or_else(|| low.find("rgba(")) {
        if let Some(end) = low[i..].find(')') {
            if let Some(c) = parse_css_color(&value[i..i + end + 1]) {
                return Some(c);
            }
        }
    }
    for tok in value.split_whitespace() {
        if let Some(c) = parse_css_color(tok) {
            return Some(c);
        }
    }
    None
}

pub(crate) fn parse_css_color(raw: &str) -> Option<ColorSpec> {
    let t = raw.trim();
    if t.is_empty() {
        return None;
    }
    if let Some(hex) = t.strip_prefix('#') {
        if hex.len() == 3 {
            let b = hex.as_bytes();
            let (r, g, bl) = (hex_digit(b[0])?, hex_digit(b[1])?, hex_digit(b[2])?);
            let rgb = (u32::from(r * 17) << 16) | (u32::from(g * 17) << 8) | u32::from(bl * 17);
            return Some(ColorSpec::Rgb(rgb));
        }
        return ColorSpec::parse_hex(t);
    }
    let low = t.to_ascii_lowercase();
    if let Some(inner) = low.strip_prefix("rgb(").or_else(|| low.strip_prefix("rgba(")).and_then(|s| s.strip_suffix(')')) {
        let nums: Vec<f64> = inner
            .split([',', '/', ' '])
            .filter(|s| !s.is_empty())
            .filter_map(|s| s.trim().parse::<f64>().ok())
            .collect();
        if nums.len() >= 3 {
            if nums.len() >= 4 && nums[3] <= 0.0 {
                return None;
            }
            let r = nums[0].round().clamp(0.0, 255.0) as u32;
            let g = nums[1].round().clamp(0.0, 255.0) as u32;
            let b = nums[2].round().clamp(0.0, 255.0) as u32;
            return Some(ColorSpec::Rgb((r << 16) | (g << 8) | b));
        }
    }
    let rgb = match low.as_str() {
        "black" => 0x000000,
        "white" => 0xFFFFFF,
        "red" => 0xFF0000,
        "lime" => 0x00FF00,
        "blue" => 0x0000FF,
        "yellow" => 0xFFFF00,
        "cyan" | "aqua" => 0x00FFFF,
        "magenta" | "fuchsia" => 0xFF00FF,
        "silver" => 0xC0C0C0,
        "gray" | "grey" => 0x808080,
        "maroon" => 0x800000,
        "olive" => 0x808000,
        "green" => 0x008000,
        "purple" => 0x800080,
        "teal" => 0x008080,
        "navy" => 0x000080,
        "orange" => 0xFFA500,
        "lightgray" | "lightgrey" => 0xD3D3D3,
        "darkgray" | "darkgrey" => 0xA9A9A9,
        "lightblue" => 0xADD8E6,
        "lightgreen" => 0x90EE90,
        "lightyellow" => 0xFFFFE0,
        "darkblue" => 0x00008B,
        "darkgreen" => 0x006400,
        "darkred" => 0x8B0000,
        "beige" => 0xF5F5DC,
        "ivory" => 0xFFFFF0,
        "whitesmoke" => 0xF5F5F5,
        "aliceblue" => 0xF0F8FF,
        "gainsboro" => 0xDCDCDC,
        _ => return None,
    };
    Some(ColorSpec::Rgb(rgb))
}

fn decode_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'&' {
            if let Some(semi) = s[i + 1..].find(';').filter(|&n| n > 0 && n <= 12) {
                let ent = &s[i + 1..i + 1 + semi];
                if let Some(ch) = decode_entity(ent) {
                    out.push(ch);
                    i += semi + 2;
                    continue;
                }
            }
        }
        let ch = s[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn decode_entity(ent: &str) -> Option<char> {
    if let Some(num) = ent.strip_prefix('#') {
        let code = if let Some(hex) = num.strip_prefix(['x', 'X']) {
            u32::from_str_radix(hex, 16).ok()?
        } else {
            num.parse::<u32>().ok()?
        };
        return char::from_u32(code).filter(|&c| c != '\0');
    }
    Some(match ent {
        "amp" | "AMP" => '&',
        "lt" | "LT" => '<',
        "gt" | "GT" => '>',
        "quot" | "QUOT" => '"',
        "apos" => '\'',
        "nbsp" | "NBSP" => ' ',
        "ndash" => '\u{2013}',
        "mdash" => '\u{2014}',
        "lsquo" => '\u{2018}',
        "rsquo" => '\u{2019}',
        "ldquo" => '\u{201C}',
        "rdquo" => '\u{201D}',
        "bull" => '\u{2022}',
        "hellip" => '\u{2026}',
        "copy" | "COPY" => '\u{00A9}',
        "reg" | "REG" => '\u{00AE}',
        "trade" => '\u{2122}',
        "euro" => '\u{20AC}',
        "pound" => '\u{00A3}',
        "yen" => '\u{00A5}',
        "cent" => '\u{00A2}',
        "deg" => '\u{00B0}',
        "plusmn" => '\u{00B1}',
        "times" => '\u{00D7}',
        "divide" => '\u{00F7}',
        "frac12" => '\u{00BD}',
        "frac14" => '\u{00BC}',
        "frac34" => '\u{00BE}',
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Format;

    #[test]
    fn opens_excel_html_report_saved_as_xls() {
        let html = concat!(
            r#"<html xmlns:o="urn:schemas-microsoft-com:office:office" xmlns:x="urn:schemas-microsoft-com:office:excel">"#,
            r#"<head><meta charset="UTF-8"></head><body><table>"#,
            r#"<tr><td colspan="4" style="font-weight:bold;font-size:14px">QR Code Placing Pendency Data - Mandal Level Office</td></tr>"#,
            r#"<tr><th style="background:#103d89;color:#fff;border:1px solid #999">S.No</th>"#,
            r#"<th style="background:#103d89;color:#fff;border:1px solid #999">Department Name</th>"#,
            r#"<th style="background:#103d89;color:#fff;border:1px solid #999">Location Level Name</th>"#,
            r#"<th style="background:#103d89;color:#fff;border:1px solid #999">OrgUnit Name</th></tr>"#,
            r#"<tr><td style="border:1px solid #ccc">1</td><td style="border:1px solid #ccc">Intermediate Education Department</td>"#,
            r#"<td style="border:1px solid #ccc">Mandal Level Office</td><td style="border:1px solid #ccc">Govt Junior Collage Pamulapadu</td></tr>"#,
            r#"<tr><td style="border:1px solid #ccc">2</td><td style="border:1px solid #ccc">Intermediate Education Department</td>"#,
            r#"<td style="border:1px solid #ccc">Mandal Level Office</td><td style="border:1px solid #ccc">Govt Junior College Akunuru</td></tr>"#,
            r#"</table></body></html>"#,
        );
        let mut wb = Workbook::open(html.as_bytes().to_vec(), "pendency.xls", DateOrder::Dmy).unwrap();
        assert_eq!(wb.imported, Some(Imported::Html));
        assert!(!wb.writes_back());
        assert_eq!(wb.save_format(), Format::Xlsx);
        assert_eq!(wb.sheets.len(), 1);
        let sh = &wb.sheets[0];
        assert_eq!(sh.name, "pendency");
        assert_eq!(sh.value(CellRef::new(0, 0)), Value::Text(Arc::from("QR Code Placing Pendency Data - Mandal Level Office")));
        assert_eq!(sh.merges, vec![Range::new(CellRef::new(0, 0), CellRef::new(0, 3))]);
        assert_eq!(sh.value(CellRef::new(1, 0)), Value::Text(Arc::from("S.No")));
        assert_eq!(sh.value(CellRef::new(2, 0)), Value::Number(1.0));
        assert_eq!(sh.value(CellRef::new(2, 3)), Value::Text(Arc::from("Govt Junior Collage Pamulapadu")));
        assert_eq!(sh.value(CellRef::new(3, 0)), Value::Number(2.0));

        // Styles: title bold 14px (10.5pt), header blue fill + white text + #999 border.
        let title_style = wb.styles.get(sh.cell(CellRef::new(0, 0)).unwrap().style);
        assert!(title_style.font.bold);
        assert_eq!(title_style.font.size, 1050);

        let hdr_style = wb.styles.get(sh.cell(CellRef::new(1, 0)).unwrap().style);
        assert!(hdr_style.font.bold);
        assert_eq!(hdr_style.font.color, Some(ColorSpec::Rgb(0xFFFFFF)));
        assert_eq!(hdr_style.fill.fg, Some(ColorSpec::Rgb(0x103D89)));
        assert_eq!(hdr_style.border.bottom.as_ref().and_then(|e| e.color.clone()), Some(ColorSpec::Rgb(0x999999)));

        // Saves cleanly as XLSX and reopens with identical data.
        let saved = wb.to_bytes(Format::Xlsx).unwrap();
        Workbook::check_saved(Format::Xlsx, &saved).unwrap();
        let reopened = Workbook::open(saved, "pendency.xlsx", DateOrder::Dmy).unwrap();
        assert_eq!(reopened.sheets[0].value(CellRef::new(0, 0)), Value::Text(Arc::from("QR Code Placing Pendency Data - Mandal Level Office")));
        assert_eq!(reopened.sheets[0].value(CellRef::new(2, 0)), Value::Number(1.0));
        assert_eq!(reopened.sheets[0].merges, vec![Range::new(CellRef::new(0, 0), CellRef::new(0, 3))]);
    }

    #[test]
    fn handles_rowspan_colspan_entities_style_classes_and_mhtml() {
        let mhtml = concat!(
            "MIME-Version: 1.0\r\n",
            "Content-Type: multipart/related; boundary=\"----=_NextPart\"\r\n\r\n",
            "------=_NextPart\r\n",
            "Content-Type: text/html; charset=\"utf-8\"\r\n",
            "Content-Transfer-Encoding: quoted-printable\r\n\r\n",
            "<html><head><style>.code { mso-number-format:\"\\@\"; background: #eee; }</style></head><body>",
            "<table><tr><td rowspan=2>Group &amp; Co</td><td>007</td></tr>",
            "<tr><td class=\"code\">00123</td></tr></table></body></html>\r\n",
            "------=_NextPart--\r\n",
        );
        let wb = Workbook::open(mhtml.as_bytes().to_vec(), "export.xls", DateOrder::Dmy).unwrap();
        let sh = &wb.sheets[0];
        assert_eq!(sh.value(CellRef::new(0, 0)), Value::Text(Arc::from("Group & Co")));
        assert_eq!(sh.value(CellRef::new(0, 1)), Value::Text(Arc::from("007")));
        assert_eq!(sh.value(CellRef::new(1, 1)), Value::Text(Arc::from("00123")));
        assert_eq!(sh.merges, vec![Range::new(CellRef::new(0, 0), CellRef::new(1, 0))]);
        let st = wb.styles.get(sh.cell(CellRef::new(1, 1)).unwrap().style);
        assert_eq!(st.fill.fg, Some(ColorSpec::Rgb(0xEEEEEE)));
    }

    #[test]
    fn hostile_spans_and_malformed_html_stay_bounded() {
        let hostile = r#"<html><body><table><tr><td colspan="999999" rowspan="999999">x<td>y</tr></table>"#;
        let wb = Workbook::open(hostile.as_bytes().to_vec(), "bad.xls", DateOrder::Dmy).unwrap();
        assert_eq!(wb.sheets[0].merges[0].end.col, MAX_SPAN - 1);
        assert_eq!(wb.sheets[0].merges[0].end.row, MAX_SPAN - 1);
    }
}
