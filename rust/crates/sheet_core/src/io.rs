//! Opening and saving workbooks in any supported format.

use crate::error::SheetError;
use crate::model::{Format, Imported, Source, Workbook};
use crate::numfmt::DateOrder;

/// Sniff the format of a file from its bytes and name.
pub fn detect_format(bytes: &[u8], name: &str) -> Option<Format> {
    let ext = std::path::Path::new(name)
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if bytes.starts_with(b"PK\x03\x04") {
        // An ODF package names itself in its first entry.
        if bytes.len() > 38 && &bytes[30..38] == b"mimetype" {
            let head = &bytes[38..bytes.len().min(120)];
            if head.windows(11).any(|w| w == b"spreadsheet") {
                return Some(Format::Ods);
            }
        }
        return Some(match ext.as_str() {
            "ods" | "ots" => Format::Ods,
            "xlsm" | "xltm" => Format::Xlsm,
            _ => Format::Xlsx,
        });
    }
    match ext.as_str() {
        "tsv" | "tab" => Some(Format::Tsv),
        "csv" | "txt" => Some(Format::Csv),
        "xlsx" | "xlsm" | "xltx" | "xltm" => Some(Format::Xlsx),
        "ods" | "ots" => Some(Format::Ods),
        _ => None,
    }
}

/// Whether bytes look like plain delimited text (CSV/TSV) saved with a legacy
/// spreadsheet extension such as `.xls`. Rejects binary files and unstructured
/// prose so corrupt `.xls` files still fail cleanly.
fn looks_like_delimited_text(bytes: &[u8]) -> Option<bool> {
    if bytes.is_empty() {
        return None;
    }
    let sample = &bytes[..bytes.len().min(64 * 1024)];
    let is_utf16 = sample.starts_with(&[0xFF, 0xFE]) || sample.starts_with(&[0xFE, 0xFF]);
    if !is_utf16 {
        // Reject NULs and non-whitespace control characters typical of corrupt binary files.
        let control = sample
            .iter()
            .filter(|&&b| b < 0x20 && !matches!(b, b'\t' | b'\n' | b'\r'))
            .count();
        if control > 0 {
            return None;
        }
    }
    let (decoded, _) = doc_encoding::decode_detected(sample, doc_encoding::Encoding::WINDOWS_1252);
    let text = decoded.text.trim();
    if text.is_empty() {
        return None;
    }
    let lines: Vec<&str> = text.lines().take(20).filter(|l| !l.trim().is_empty()).collect();
    if lines.len() < 2 {
        return None;
    }
    // Require a consistent delimiter (`\t`, `,`, `;`) producing >= 2 fields.
    for (delim, is_tsv) in [('\t', true), (',', false), (';', false)] {
        let counts: Vec<usize> = lines.iter().map(|l| crate::csv::parse_records(l, delim, 1).pop().map_or(0, |r| r.len())).collect();
        let cols = counts[0];
        if cols >= 2 && counts.iter().filter(|&&c| c == cols).count() * 2 >= counts.len() {
            return Some(is_tsv);
        }
    }
    None
}

impl Workbook {
    /// Read a workbook from a file's bytes; `name` gives the extension.
    pub fn open(bytes: Vec<u8>, name: &str, date_order: DateOrder) -> Result<Workbook, SheetError> {
        let ext = std::path::Path::new(name)
            .extension()
            .map(|e| e.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        if matches!(ext.as_str(), "sxc" | "xlsb" | "numbers") {
            return crate::vintage::package(bytes, &ext, date_order);
        }
        if let Some(result) = crate::vintage::open(&bytes, &ext, date_order) {
            return result;
        }
        // A flat OpenDocument spreadsheet is XML whatever its name: it is
        // read as the package it stands for, and saved as one.
        if let Some(mimetype) = doc_odf::flat_mimetype(&bytes) {
            if !mimetype.starts_with(doc_odf::SPREADSHEET) {
                return Err(SheetError::Unsupported("This OpenDocument file is not a spreadsheet.".into()));
            }
            let package = doc_odf::unflatten(&bytes).map_err(|e| SheetError::Corrupt(format!("This spreadsheet is damaged: {e}.")))?;
            let mut wb = crate::ods::read(package, date_order)?;
            wb.imported = Some(Imported::Fods);
            wb.warnings.insert(0, "This is a flat OpenDocument spreadsheet (.fods). It will be saved as an OpenDocument spreadsheet (.ods).".into());
            return Ok(wb);
        }
        // Excel 97-2003 (and WPS) workbooks, and password-protected XLSX,
        // are compound files.
        if doc_cfb::is_cfb(&bytes) {
            return crate::xls::read(bytes, date_order);
        }
        // SpreadsheetML 2003 XML (often saved as `.xls` or `.xml`).
        if !bytes.starts_with(b"PK\x03\x04") && crate::xml2003::is_spreadsheet_ml_2003(&bytes) {
            return crate::xml2003::read(&bytes, date_order);
        }
        // HTML and MHTML table exports (commonly saved as `.xls`, `.xlt`,
        // `.xlsx`, `.mht`, or `.html`). Leave plain `.csv`/`.tsv` alone unless
        // the file explicitly declares Excel HTML namespaces.
        let is_delimited_ext = matches!(ext.as_str(), "csv" | "tsv" | "tab" | "txt");
        if !bytes.starts_with(b"PK\x03\x04")
            && ((!is_delimited_ext && crate::html::looks_like_html_or_mhtml(&bytes))
                || crate::html::is_excel_html(&bytes))
        {
            return crate::html::read(&bytes, name, date_order);
        }
        match detect_format(&bytes, name) {
            Some(Format::Xlsx) | Some(Format::Xlsm) => crate::xlsx::read(bytes, date_order),
            Some(Format::Ods) => crate::ods::read(bytes, date_order),
            Some(Format::Csv) => crate::csv::read(&bytes, name, false, date_order),
            Some(Format::Tsv) => crate::csv::read(&bytes, name, true, date_order),
            None => {
                // Web portals also export plain TSV/CSV with a `.xls` extension.
                if matches!(ext.as_str(), "xls" | "xlt" | "et" | "ett") {
                    if let Some(is_tsv) = looks_like_delimited_text(&bytes) {
                        let mut wb = crate::csv::read(&bytes, name, is_tsv, date_order)?;
                        wb.format = None;
                        wb.imported = Some(Imported::Xls);
                        wb.warnings.insert(
                            0,
                            "This file contains plain delimited text with a .xls extension. It will be saved as an Excel workbook (.xlsx)."
                                .into(),
                        );
                        return Ok(wb);
                    }
                }
                Err(SheetError::Unsupported("This file is not a spreadsheet DocHelper can open.".into()))
            }
        }
    }

    /// A new workbook for the locale.
    pub fn blank(date_order: DateOrder) -> Workbook {
        Workbook {
            date_order,
            ..Workbook::new()
        }
    }

    /// The file's bytes in a format. Nothing about the workbook changes
    /// until [`Workbook::saved`] is called with them.
    pub fn to_bytes(&mut self, format: Format) -> Result<Vec<u8>, SheetError> {
        match format {
            Format::Xlsx | Format::Xlsm => crate::xlsx::write(self, format),
            Format::Ods => crate::ods::write(self),
            Format::Csv | Format::Tsv => {
                if matches!(&self.source, Source::Csv(f) if f.incomplete) {
                    return Err(SheetError::Unsupported(
                        "Some records or characters could not be read. Save a separate XLSX copy instead.".into(),
                    ));
                }
                let delimiter = if format == Format::Tsv { '\t' } else { self.csv_delimiter(',') };
                let (bytes, lost) = crate::csv::write(self, Some(delimiter));
                if lost != 0 {
                    return Err(SheetError::Unsupported(format!(
                        "{lost} characters cannot be saved in this encoding. Save an XLSX copy instead."
                    )));
                }
                Ok(bytes)
            }
        }
    }

    fn csv_delimiter(&self, default: char) -> char {
        match &self.source {
            Source::Csv(f) if f.delimiter != '\t' => f.delimiter,
            _ => default,
        }
    }

    /// Whether `bytes`, about to be saved in `format`, read back: the package
    /// opens and its workbook part comes out whole (CRC checked). A save runs
    /// this before it replaces the file.
    pub fn check_saved(format: Format, bytes: &[u8]) -> Result<(), SheetError> {
        let corrupt = |e: doc_opc::OpcError| SheetError::Corrupt(format!("The saved workbook did not read back: {e}"));
        match format {
            Format::Xlsx | Format::Xlsm => {
                let opc = doc_opc::Package::open(bytes.to_vec()).map_err(corrupt)?;
                let main = opc.main_part().map_err(corrupt)?;
                opc.read(&main).map_err(corrupt)?;
            }
            Format::Ods => {
                let opc = doc_opc::Package::open(bytes.to_vec()).map_err(corrupt)?;
                opc.read("content.xml").map_err(corrupt)?;
            }
            Format::Csv | Format::Tsv => {}
        }
        Ok(())
    }

    /// The workbook was written to its file in `format` as `bytes`: from now
    /// on saving builds on that file.
    pub fn saved(&mut self, format: Format, bytes: Vec<u8>) -> Result<(), SheetError> {
        match format {
            Format::Xlsx | Format::Xlsm => match &mut self.source {
                Source::Xlsx(pkg) => {
                    pkg.opc = doc_opc::Package::open(bytes).map_err(|e| SheetError::Corrupt(e.to_string()))?;
                }
                _ => {
                    let mut fresh = crate::xlsx::read(bytes, self.date_order)?;
                    for (mine, theirs) in self.sheets.iter_mut().zip(fresh.sheets.iter_mut()) {
                        mine.xlsx = theirs.xlsx.take();
                    }
                    self.source = std::mem::take(&mut fresh.source);
                }
            },
            Format::Ods => {
                let mut fresh = crate::ods::read(bytes, self.date_order)?;
                for (mine, theirs) in self.sheets.iter_mut().zip(fresh.sheets.iter_mut()) {
                    mine.ods = theirs.ods.take();
                }
                self.source = std::mem::take(&mut fresh.source);
            }
            Format::Csv | Format::Tsv => {
                let previous = match &self.source {
                    Source::Csv(f) => f.clone(),
                    _ => crate::csv::CsvFormat::default(),
                };
                self.source = Source::Csv(crate::csv::CsvFormat {
                    delimiter: if format == Format::Tsv { '\t' } else { self.csv_delimiter(',') },
                    ..previous
                });
            }
        }
        self.format = Some(format);
        self.styles.original = self.styles.len();
        for s in &mut self.sheets {
            s.modified = false;
        }
        self.structure_changed = false;
        self.styles_changed = false;
        self.dirty = false;
        Ok(())
    }
}
