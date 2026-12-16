// Ported from pintaildb-excel src/excel/include/xlsx/xlsx_appender.hpp and
// src/excel/include/xlsx/parsers/{workbook_append_parser,styles_append_parser}.hpp @ 253b166: COPY TO an
// existing workbook with MODE 'append' (a new sheet) or 'replace' (a sheet of the same name rewritten), by
// rebuilding the archive: its other entries are copied as they are stored, and its metadata is patched.

use std::collections::{HashMap, HashSet};
use std::io::Read;

use pintaildb_common::{Error, ErrorKind, Result};

use crate::parsers::{leading_integer, relations};
use crate::xml::{XmlEvent, XmlReader, attribute, match_tag};
use crate::zip::ZipArchive;
use crate::zip_write::ZipWriter;

fn io_error(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::Io, message)
}

fn invalid_input(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::InvalidInput, message)
}

/// `XLSXSheetEntry`
struct SheetEntry {
    name: String,
    rid: String,
    sheet_id: String,
}

/// `WorkBookAppendParser::GetSheets`
fn workbook_sheets(xml: &mut XmlReader) -> Result<Vec<SheetEntry>> {
    #[derive(PartialEq)]
    enum State {
        Start,
        Workbook,
        Sheets,
        Sheet,
    }
    let mut state = State::Start;
    let mut sheets = Vec::new();
    loop {
        match xml.next()? {
            XmlEvent::Start(start) => {
                let name = start.name();
                match state {
                    State::Start if match_tag(b"workbook", name.as_ref()) => state = State::Workbook,
                    State::Workbook if match_tag(b"sheets", name.as_ref()) => state = State::Sheets,
                    State::Sheets if match_tag(b"sheet", name.as_ref()) => {
                        state = State::Sheet;
                        let entry = SheetEntry {
                            name: attribute(&start, b"name")?.unwrap_or_default(),
                            rid: attribute(&start, b"r:id")?.unwrap_or_default(),
                            sheet_id: attribute(&start, b"sheetId")?.unwrap_or_default(),
                        };
                        if entry.name.is_empty() || entry.rid.is_empty() {
                            return Err(invalid_input("Invalid sheet entry in workbook.xml"));
                        }
                        sheets.push(entry);
                    }
                    _ => {}
                }
            }
            XmlEvent::End(name) => match state {
                State::Sheet if match_tag(b"sheet", &name) => state = State::Sheets,
                State::Sheets if match_tag(b"sheets", &name) => state = State::Workbook,
                State::Workbook if match_tag(b"workbook", &name) => break,
                _ => {}
            },
            XmlEvent::Text(_) => {}
            XmlEvent::Eof => break,
        }
    }
    Ok(sheets)
}

/// The number formats (id and code) and the number format id of each cell style.
type StyleTables = (Vec<(u64, String)>, Vec<u64>);

/// `StylesAppendParser`: the number formats (id and code) and the number format of each cell style.
fn styles(xml: &mut XmlReader) -> Result<StyleTables> {
    #[derive(PartialEq)]
    enum State {
        Start,
        StyleSheet,
        NumFmts,
        NumFmt,
        CellXfs,
        Xf,
    }
    let id = |text: Option<String>| text.map(|t| leading_integer(t.as_bytes()) as u64);
    let mut state = State::Start;
    let mut num_fmts = Vec::new();
    let mut cell_xfs = Vec::new();
    loop {
        match xml.next()? {
            XmlEvent::Start(start) => {
                let name = start.name();
                let name = name.as_ref();
                match state {
                    State::Start if match_tag(b"styleSheet", name) => state = State::StyleSheet,
                    State::StyleSheet if match_tag(b"numFmts", name) => state = State::NumFmts,
                    State::StyleSheet if match_tag(b"cellXfs", name) => state = State::CellXfs,
                    State::NumFmts if match_tag(b"numFmt", name) => {
                        state = State::NumFmt;
                        let Some(num_fmt_id) = id(attribute(&start, b"numFmtId")?) else {
                            return Err(invalid_input("Invalid numFmt entry in styles.xml"));
                        };
                        num_fmts.push((num_fmt_id, attribute(&start, b"formatCode")?.unwrap_or_default()));
                    }
                    State::CellXfs if match_tag(b"xf", name) => {
                        state = State::Xf;
                        cell_xfs.push(id(attribute(&start, b"numFmtId")?).unwrap_or(0));
                    }
                    _ => {}
                }
            }
            XmlEvent::End(name) => match state {
                State::NumFmt if match_tag(b"numFmt", &name) => state = State::NumFmts,
                State::Xf if match_tag(b"xf", &name) => state = State::CellXfs,
                State::NumFmts if match_tag(b"numFmts", &name) => state = State::StyleSheet,
                State::CellXfs if match_tag(b"cellXfs", &name) => state = State::StyleSheet,
                State::StyleSheet if match_tag(b"styleSheet", &name) => break,
                _ => {}
            },
            XmlEvent::Text(_) => {}
            XmlEvent::Eof => break,
        }
    }
    Ok((num_fmts, cell_xfs))
}

/// The style indices of the typed cells: date, timestamp without milliseconds, time, timestamp, boolean.
pub type StyleIndices = [usize; 5];

/// `ResolvedStyles`: the cell styles of the formats the writer uses, and what styles.xml needs added for them.
#[derive(Default)]
struct ResolvedStyles {
    indices: StyleIndices,
    num_fmt_inserts: Vec<String>,
    xf_inserts: Vec<String>,
    new_num_fmts_count: usize,
    new_cell_xfs_count: usize,
}

/// `ResolveStyles`: each format the writer uses, found among the workbook's or added to them.
fn resolve_styles(num_fmts: &[(u64, String)], cell_xfs: &[u64]) -> ResolvedStyles {
    // attribute values are unescaped as read, and escaped again where written
    const NEEDED: [(&str, &str); 5] = [
        ("dd/mm/yy", "dd/mm/yy"),
        ("dd/mm/yyyy\\ hh:mm:ss", "dd/mm/yyyy\\ hh:mm:ss"),
        ("hh:mm:ss", "hh:mm:ss"),
        ("dd/mm/yyyy\\ hh:mm:ss.000", "dd/mm/yyyy\\ hh:mm:ss.000"),
        (
            "\"TRUE\";\"TRUE\";\"FALSE\"",
            "&quot;TRUE&quot;;&quot;TRUE&quot;;&quot;FALSE&quot;",
        ),
    ];
    let mut result = ResolvedStyles::default();
    let mut effective_num_fmts = num_fmts.to_vec();
    let mut effective_cell_xfs = cell_xfs.to_vec();
    let mut next_custom_id = num_fmts.iter().map(|(id, _)| id + 1).fold(165, u64::max);
    for (slot, (code, code_xml)) in NEEDED.iter().enumerate() {
        let num_fmt_id = match effective_num_fmts.iter().find(|(_, c)| c == code) {
            Some((id, _)) => *id,
            None => {
                let id = next_custom_id;
                next_custom_id += 1;
                effective_num_fmts.push((id, code.to_string()));
                result
                    .num_fmt_inserts
                    .push(format!(r#"<numFmt formatCode="{code_xml}" numFmtId="{id}"/>"#));
                id
            }
        };
        let xf = match effective_cell_xfs.iter().position(|&id| id == num_fmt_id) {
            Some(xf) => xf,
            None => {
                effective_cell_xfs.push(num_fmt_id);
                result
                    .xf_inserts
                    .push(format!(r#"<xf numFmtId="{num_fmt_id}" xfId="0"/>"#));
                effective_cell_xfs.len() - 1
            }
        };
        result.indices[slot] = xf;
    }
    result.new_num_fmts_count = effective_num_fmts.len();
    result.new_cell_xfs_count = effective_cell_xfs.len();
    result
}

/// The `count="..."` of the element that starts with `open` in `xml`, set to `count`.
fn set_count(xml: &mut String, open: &str, count: usize) {
    let Some(open_pos) = xml.find(open) else {
        return;
    };
    let Some(tag_end) = xml[open_pos..].find('>').map(|end| open_pos + end) else {
        return;
    };
    let Some(count_pos) = xml[open_pos..].find("count=\"").map(|at| open_pos + at) else {
        return;
    };
    if count_pos >= tag_end {
        return;
    }
    let start = count_pos + "count=\"".len();
    if let Some(end) = xml[start..].find('"').map(|end| start + end) {
        xml.replace_range(start..end, &count.to_string());
    }
}

/// `PatchStylesXml`
fn patch_styles_xml(original: &str, resolved: &ResolvedStyles) -> Result<String> {
    let mut patched = original.to_string();
    if !resolved.xf_inserts.is_empty() {
        let Some(close) = patched.rfind("</cellXfs>") else {
            return Err(io_error("Cannot patch styles.xml: missing </cellXfs>"));
        };
        patched.insert_str(close, &resolved.xf_inserts.concat());
        set_count(&mut patched, "<cellXfs", resolved.new_cell_xfs_count);
    }
    if !resolved.num_fmt_inserts.is_empty() {
        let inserts = resolved.num_fmt_inserts.concat();
        match patched.rfind("</numFmts>") {
            Some(close) => {
                patched.insert_str(close, &inserts);
                set_count(&mut patched, "<numFmts", resolved.new_num_fmts_count);
            }
            None => {
                let Some(open) = patched.find("<styleSheet") else {
                    return Err(io_error("Cannot patch styles.xml: missing <styleSheet>"));
                };
                let Some(close) = patched[open..].find('>').map(|end| open + end) else {
                    return Err(io_error("Cannot patch styles.xml: malformed <styleSheet>"));
                };
                let block = format!(
                    r#"<numFmts count="{}">{inserts}</numFmts>"#,
                    resolved.num_fmt_inserts.len()
                );
                patched.insert_str(close + 1, &block);
            }
        }
    }
    Ok(patched)
}

/// `ParseRidNumber`: N of "rIdN", or 0.
fn rid_number(rid: &str) -> u64 {
    match rid.strip_prefix("rId") {
        Some(digits) if !digits.is_empty() && digits.bytes().all(|c| c.is_ascii_digit()) => {
            digits.parse().unwrap_or(u64::MAX)
        }
        _ => 0,
    }
}

/// `ReadEntryAsString`
fn read_entry(archive: &ZipArchive, name: &str) -> Result<String> {
    let Some(mut entry) = archive.open_entry(name)? else {
        return Err(io_error(format!("Required entry '{name}' not found in xlsx file")));
    };
    let mut bytes = Vec::new();
    entry
        .read_to_end(&mut bytes)
        .map_err(|e| io_error(format!("Failed to read entry \"{name}\": {e}")))?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// `XLSXAppender`: the archive being rebuilt, and what its metadata becomes once the sheet is written.
pub struct Appender {
    /// the path the sheet of the archive is written at, "xl/worksheets/sheetN.xml"
    pub sheet_path: String,
    pub styles: StyleIndices,
    sheet_name: String,
    replaced_existing: bool,
    new_sheet_filename: String,
    new_sheet_id: u64,
    new_rid_num: u64,
    content_types: String,
    workbook_xml: String,
    workbook_rels_xml: String,
    styles_xml: String,
    resolved: ResolvedStyles,
    styles_need_patch: bool,
    /// the file written, and the path it is renamed to once it is complete
    write_path: String,
    dest_path: String,
}

impl Appender {
    /// The constructor of `XLSXAppender`: the workbook at `path` read, and a new archive begun with what it keeps of
    /// it. Returns the writer of the new archive.
    pub fn begin(path: &str, sheet_name: &str, replace: bool) -> Result<(Self, ZipWriter)> {
        let source = ZipArchive::open(path)?;
        let content_types = read_entry(&source, "[Content_Types].xml")?;
        let workbook_xml = read_entry(&source, "xl/workbook.xml")?;
        let workbook_rels_xml = read_entry(&source, "xl/_rels/workbook.xml.rels")?;
        let styles_xml = read_entry(&source, "xl/styles.xml")?;
        let open = |name: &str| -> Result<XmlReader> {
            source
                .open_entry(name)?
                .map(XmlReader::new)
                .ok_or_else(|| io_error(format!("{name} missing in source")))
        };
        let sheets = workbook_sheets(&mut open("xl/workbook.xml")?)?;
        let rels = relations(&mut open("xl/_rels/workbook.xml.rels")?)?;
        let (num_fmts, cell_xfs) = styles(&mut open("xl/styles.xml")?)?;
        let resolved = resolve_styles(&num_fmts, &cell_xfs);
        let styles_need_patch = !resolved.num_fmt_inserts.is_empty() || !resolved.xf_inserts.is_empty();

        // the sheet's name, ids and file
        let target_lower = sheet_name.to_ascii_lowercase();
        let collision = sheets
            .iter()
            .position(|sheet| sheet.name.to_ascii_lowercase() == target_lower);
        let mut rewrite: HashSet<String> = HashSet::new();
        let (new_sheet_filename, new_sheet_id, new_rid_num) = if replace {
            let Some(index) = collision else {
                return Err(invalid_input(format!(
                    "Sheet '{sheet_name}' not found in '{path}' (REPLACE)"
                )));
            };
            // the sheet keeps its rId, sheetId and file, so what refers to it still does
            let existing = &sheets[index];
            let sheet_id = if existing.sheet_id.is_empty() {
                index as u64 + 1
            } else {
                leading_integer(existing.sheet_id.as_bytes()) as u64
            };
            let Some(target) = rels
                .iter()
                .find(|rel| rel.id == existing.rid)
                .map(|rel| rel.target.clone())
            else {
                return Err(io_error(format!(
                    "Could not resolve relationship '{}' for sheet '{sheet_name}'",
                    existing.rid
                )));
            };
            let full_target = match target.strip_prefix('/') {
                Some(absolute) => absolute.to_string(),
                None => format!("xl/{target}"),
            };
            let filename = full_target.rsplit('/').next().unwrap_or(&full_target).to_string();
            if full_target != format!("xl/worksheets/{filename}") {
                return Err(io_error(format!(
                    "REPLACE not supported: sheet '{sheet_name}' is stored at '{full_target}', expected \
                     xl/worksheets/<name>"
                )));
            }
            rewrite.insert(full_target);
            (filename, sheet_id, rid_number(&existing.rid))
        } else {
            if collision.is_some() {
                return Err(invalid_input(format!(
                    "Sheet '{sheet_name}' already exists in '{path}' (use REPLACE to overwrite)"
                )));
            }
            let max_sheet_id = sheets
                .iter()
                .filter(|sheet| !sheet.sheet_id.is_empty())
                .map(|sheet| leading_integer(sheet.sheet_id.as_bytes()) as u64)
                .max()
                .unwrap_or(0);
            let max_rid = rels.iter().map(|rel| rid_number(&rel.id)).max().unwrap_or(0);
            // a sheetN.xml that no worksheet has
            let used: HashSet<u64> = rels
                .iter()
                .filter(|rel| rel.ty.ends_with("/worksheet"))
                .filter_map(|rel| {
                    let leaf = rel.target.rsplit('/').next().unwrap_or(&rel.target);
                    let digits = leaf.strip_prefix("sheet")?.strip_suffix(".xml")?;
                    (!digits.is_empty() && digits.bytes().all(|c| c.is_ascii_digit()))
                        .then(|| digits.parse().unwrap_or(u64::MAX))
                })
                .collect();
            let index = (1..).find(|i| !used.contains(i)).expect("a free sheet number");
            for name in ["[Content_Types].xml", "xl/workbook.xml", "xl/_rels/workbook.xml.rels"] {
                rewrite.insert(name.to_string());
            }
            (format!("sheet{index}.xml"), max_sheet_id + 1, max_rid + 1)
        };
        if styles_need_patch {
            rewrite.insert("xl/styles.xml".to_string());
        }

        // the new archive is written beside the old one, and takes its place once it is complete
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let sequence = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let write_path = format!("{path}.xlsxapp.tmp.{nanos}.{sequence}");
        let _ = std::fs::remove_file(&write_path);
        let mut writer = ZipWriter::create(&write_path)?;

        // the entries kept, as they are stored: the last of each name (per OOXML), and no directories
        let entries = source.entries();
        let last: HashMap<&str, usize> = entries.iter().enumerate().map(|(i, e)| (e.name.as_str(), i)).collect();
        for (index, entry) in entries.iter().enumerate() {
            if last[entry.name.as_str()] != index || rewrite.contains(&entry.name) || entry.name.ends_with('/') {
                continue;
            }
            let copied = source.raw_entry(entry).and_then(|raw| writer.copy_raw(entry, raw));
            if let Err(error) = copied {
                drop(writer);
                let _ = std::fs::remove_file(&write_path);
                return Err(error);
            }
        }
        Ok((
            Self {
                sheet_path: format!("xl/worksheets/{new_sheet_filename}"),
                styles: resolved.indices,
                sheet_name: sheet_name.to_string(),
                replaced_existing: replace,
                new_sheet_filename,
                new_sheet_id,
                new_rid_num,
                content_types,
                workbook_xml,
                workbook_rels_xml,
                styles_xml,
                resolved,
                styles_need_patch,
                write_path,
                dest_path: path.to_string(),
            },
            writer,
        ))
    }

    /// `EmitMetadata` and the rest of `Finish`: the metadata patched, the archive completed, and moved in place of
    /// the workbook.
    pub fn finish(self, mut writer: ZipWriter) -> Result<()> {
        let result = self
            .emit_metadata(&mut writer)
            .and_then(|_| writer.finalize())
            .and_then(|_| {
                std::fs::rename(&self.write_path, &self.dest_path).map_err(|e| {
                    io_error(format!(
                        "Could not move \"{}\" to \"{}\": {e}",
                        self.write_path, self.dest_path
                    ))
                })
            });
        if result.is_err() {
            let _ = std::fs::remove_file(&self.write_path);
        }
        result
    }

    /// The archive was not completed: the file begun for it goes.
    pub fn abandon(&self) {
        let _ = std::fs::remove_file(&self.write_path);
    }

    fn emit_metadata(&self, writer: &mut ZipWriter) -> Result<()> {
        let mut file = |name: &str, content: &str| -> Result<()> {
            writer.begin_file(name)?;
            writer.write(content.as_bytes())?;
            writer.end_file()
        };
        // APPEND: the workbook's metadata names the new sheet; REPLACE keeps it as it is
        if !self.replaced_existing {
            let insert = |original: &str, close: &str, part: &str, what: &str| -> Result<String> {
                let Some(at) = original.rfind(close) else {
                    return Err(io_error(format!("Cannot patch {what}: missing {close}")));
                };
                let mut result = original.to_string();
                result.insert_str(at, part);
                Ok(result)
            };
            let filename = &self.new_sheet_filename;
            file(
                "[Content_Types].xml",
                &insert(
                    &self.content_types,
                    "</Types>",
                    &format!(
                        r#"<Override PartName="/xl/worksheets/{filename}" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>"#
                    ),
                    "[Content_Types].xml",
                )?,
            )?;
            let mut sheet_name = Vec::new();
            crate::copy::escape_xml_into(self.sheet_name.as_bytes(), &mut sheet_name);
            let sheet_name = String::from_utf8_lossy(&sheet_name);
            file(
                "xl/workbook.xml",
                &insert(
                    &self.workbook_xml,
                    "</sheets>",
                    &format!(
                        r#"<sheet name="{sheet_name}" state="visible" sheetId="{}" r:id="rId{}"/>"#,
                        self.new_sheet_id, self.new_rid_num
                    ),
                    "xl/workbook.xml",
                )?,
            )?;
            file(
                "xl/_rels/workbook.xml.rels",
                &insert(
                    &self.workbook_rels_xml,
                    "</Relationships>",
                    &format!(
                        r#"<Relationship Id="rId{}" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/{filename}"/>"#,
                        self.new_rid_num
                    ),
                    "xl/_rels/workbook.xml.rels",
                )?,
            )?;
        }
        if self.styles_need_patch {
            file("xl/styles.xml", &patch_styles_xml(&self.styles_xml, &self.resolved)?)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn styles_found_or_added() {
        // the writer's own styles: nothing to add
        let own: Vec<(u64, String)> = vec![
            (164, "General".into()),
            (165, "dd/mm/yy".into()),
            (166, "dd/mm/yyyy\\ hh:mm:ss".into()),
            (167, "hh:mm:ss".into()),
            (168, "dd/mm/yyyy\\ hh:mm:ss.000".into()),
            (169, "\"TRUE\";\"TRUE\";\"FALSE\"".into()),
        ];
        let resolved = resolve_styles(&own, &[164, 165, 166, 167, 168, 169]);
        assert_eq!(resolved.indices, [1, 2, 3, 4, 5]);
        assert!(resolved.num_fmt_inserts.is_empty() && resolved.xf_inserts.is_empty());
        // a workbook without them: each added after its highest format
        let resolved = resolve_styles(&[(170, "0.00".into())], &[0]);
        assert_eq!(resolved.indices, [1, 2, 3, 4, 5]);
        assert_eq!(
            resolved.num_fmt_inserts[0],
            r#"<numFmt formatCode="dd/mm/yy" numFmtId="171"/>"#
        );
        let patched = patch_styles_xml(
            r#"<styleSheet><numFmts count="1"><numFmt numFmtId="170" formatCode="0.00"/></numFmts><cellXfs count="1"><xf numFmtId="0"/></cellXfs></styleSheet>"#,
            &resolved,
        )
        .unwrap();
        assert!(patched.contains(r#"<numFmts count="6">"#) && patched.contains(r#"<cellXfs count="6">"#));
    }

    #[test]
    fn rids() {
        assert_eq!(rid_number("rId12"), 12);
        assert_eq!(rid_number("rId"), 0);
        assert_eq!(rid_number("id3"), 0);
    }
}
