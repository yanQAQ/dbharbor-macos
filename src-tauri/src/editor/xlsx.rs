//! 零新增依赖、零 `unsafe` 的流式 OOXML（`.xlsx`）写出器。
//!
//! 直接复用项目已有的 `flate2`（RFC 1951 Deflate + IEEE 802.3 CRC-32）拼装标准 PKZIP 2.0
//! 与 ECMA-376 SpreadsheetML：
//! - 工作表 `xl/worksheets/sheet1.xml` 边写边压缩到可寻址的临时文件，不把整张表缓存在内存里；
//! - 空值（`NULL`）省略 `<c>` 单元格，空字符串写成显式 `inlineStr`，两者在 Excel / Numbers 里分得开；
//! - 整数与小数仅在有限且有效数字不超过 15 位（IEEE 754 双精度无损范围）时写为数值单元格，
//!   超过 15 位的 64 位雪花 ID 或高精度 `DECIMAL` 改写为 `inlineStr`，避免被 Excel 静默抹尾；
//! - 所有字符串按 XML 1.0 与 OOXML `ST_Xstring`（`_xHHHH_`）规则转义，拒绝非法控制字符破坏工作簿；
//! - 严守 Excel 硬上限（1,048,576 行、16,384 列、单格 32,767 UTF-16 单元），超格截断并汇总警告。

use std::io::{Seek, SeekFrom, Write};

use flate2::{write::DeflateEncoder, Compression, Crc};

use crate::{
    drivers::{CellKind, DbCell},
    error::{AppError, ErrorCode},
};

/// Excel 单个工作表的硬上限（含可选表头行）。
pub const MAX_XLSX_ROWS: usize = 1_048_576;
/// Excel 单个工作表的最大列数（`XFD`）。
pub const MAX_XLSX_COLS: usize = 16_384;
/// Excel 单个单元格最大 UTF-16 编码单元数。
pub const MAX_XLSX_CELL_UTF16: usize = 32_767;
/// 工作表名最大 UTF-16 编码单元数。
const MAX_SHEET_NAME_UTF16: usize = 31;
/// 固定 DOS 时间戳（2026-01-01 00:00:00），输出确定且兼容全部解压实现。
const DOS_TIME: u16 = 0x0000;
const DOS_DATE: u16 = ((2026 - 1980) << 9) | (1 << 5) | 1;

fn invalid(message: impl Into<String>) -> AppError {
    AppError::new(ErrorCode::Validation, message)
}

fn io_err(err: impl std::fmt::Display) -> AppError {
    AppError::new(ErrorCode::Io, format!("写入 XLSX 文件失败：{err}"))
}

// ---------------------------------------------------------------------------
// 极简标准 PKZIP 2.0 写出器（Deflate + CRC32 + UTF-8 文件名标志）
// ---------------------------------------------------------------------------

struct CentralEntry {
    name: Vec<u8>,
    crc32: u32,
    compressed_size: u32,
    uncompressed_size: u32,
    local_header_offset: u32,
}

struct CountingWriter<'a, W: Write> {
    inner: &'a mut W,
    written: u64,
}

impl<W: Write> Write for CountingWriter<'_, W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.written = self.written.saturating_add(n as u64);
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

struct ZipWriter<W: Write + Seek> {
    inner: W,
    entries: Vec<CentralEntry>,
    max_uncompressed: u64,
    total_uncompressed: u64,
}

impl<W: Write + Seek> ZipWriter<W> {
    fn new(inner: W, max_uncompressed: u64) -> Self {
        Self {
            inner,
            entries: Vec::new(),
            max_uncompressed,
            total_uncompressed: 0,
        }
    }

    fn write_stored_entry(&mut self, name: &str, data: &[u8]) -> Result<(), AppError> {
        let mut stream = self.start_entry(name)?;
        stream.write_all(data)?;
        stream.finish()
    }

    fn start_entry(&mut self, name: &str) -> Result<ZipEntryWriter<'_, W>, AppError> {
        let name_bytes = name.as_bytes();
        let name_len =
            u16::try_from(name_bytes.len()).map_err(|_| AppError::internal("ZIP 条目名过长"))?;
        let offset = self.inner.stream_position().map_err(io_err)?;
        let offset_u32 = u32::try_from(offset)
            .map_err(|_| invalid("导出的 XLSX 文件超过 4 GiB 标准 ZIP 上限"))?;

        // Local File Header（30 字节 + 文件名），CRC 与大小先占位，写完条目后回填
        let mut header = [0u8; 30];
        header[0..4].copy_from_slice(&0x0403_4b50u32.to_le_bytes());
        header[4..6].copy_from_slice(&20u16.to_le_bytes()); // version needed: 2.0
        header[6..8].copy_from_slice(&0x0800u16.to_le_bytes()); // UTF-8 filename flag
        header[8..10].copy_from_slice(&8u16.to_le_bytes()); // Deflate
        header[10..12].copy_from_slice(&DOS_TIME.to_le_bytes());
        header[12..14].copy_from_slice(&DOS_DATE.to_le_bytes());
        header[26..28].copy_from_slice(&name_len.to_le_bytes());
        self.inner.write_all(&header).map_err(io_err)?;
        self.inner.write_all(name_bytes).map_err(io_err)?;

        let remaining_budget = self
            .max_uncompressed
            .saturating_sub(self.total_uncompressed);
        let encoder = DeflateEncoder::new(
            CountingWriter {
                inner: &mut self.inner,
                written: 0,
            },
            Compression::default(),
        );
        Ok(ZipEntryWriter {
            entries: &mut self.entries,
            total_uncompressed: &mut self.total_uncompressed,
            name: name_bytes.to_vec(),
            local_header_offset: offset_u32,
            crc: Crc::new(),
            uncompressed: 0,
            remaining_budget,
            encoder: Some(encoder),
        })
    }

    fn finish(mut self) -> Result<u64, AppError> {
        let cd_offset = self.inner.stream_position().map_err(io_err)?;
        let cd_offset_u32 = u32::try_from(cd_offset)
            .map_err(|_| invalid("导出的 XLSX 文件超过 4 GiB 标准 ZIP 上限"))?;

        for entry in &self.entries {
            let name_len = u16::try_from(entry.name.len())
                .map_err(|_| AppError::internal("ZIP 条目名过长"))?;
            let mut cd = [0u8; 46];
            cd[0..4].copy_from_slice(&0x0201_4b50u32.to_le_bytes());
            cd[4..6].copy_from_slice(&20u16.to_le_bytes()); // version made by
            cd[6..8].copy_from_slice(&20u16.to_le_bytes()); // version needed
            cd[8..10].copy_from_slice(&0x0800u16.to_le_bytes()); // UTF-8
            cd[10..12].copy_from_slice(&8u16.to_le_bytes()); // Deflate
            cd[12..14].copy_from_slice(&DOS_TIME.to_le_bytes());
            cd[14..16].copy_from_slice(&DOS_DATE.to_le_bytes());
            cd[16..20].copy_from_slice(&entry.crc32.to_le_bytes());
            cd[20..24].copy_from_slice(&entry.compressed_size.to_le_bytes());
            cd[24..28].copy_from_slice(&entry.uncompressed_size.to_le_bytes());
            cd[28..30].copy_from_slice(&name_len.to_le_bytes());
            cd[42..46].copy_from_slice(&entry.local_header_offset.to_le_bytes());
            self.inner.write_all(&cd).map_err(io_err)?;
            self.inner.write_all(&entry.name).map_err(io_err)?;
        }

        let cd_end = self.inner.stream_position().map_err(io_err)?;
        let cd_size = u32::try_from(cd_end.saturating_sub(cd_offset))
            .map_err(|_| invalid("导出的 XLSX 中央目录超过上限"))?;
        let count = u16::try_from(self.entries.len())
            .map_err(|_| AppError::internal("ZIP 条目数超过上限"))?;

        let mut eocd = [0u8; 22];
        eocd[0..4].copy_from_slice(&0x0605_4b50u32.to_le_bytes());
        eocd[8..10].copy_from_slice(&count.to_le_bytes());
        eocd[10..12].copy_from_slice(&count.to_le_bytes());
        eocd[12..16].copy_from_slice(&cd_size.to_le_bytes());
        eocd[16..20].copy_from_slice(&cd_offset_u32.to_le_bytes());
        self.inner.write_all(&eocd).map_err(io_err)?;
        self.inner.flush().map_err(io_err)?;
        self.inner.stream_position().map_err(io_err)
    }
}

struct ZipEntryWriter<'a, W: Write + Seek> {
    entries: &'a mut Vec<CentralEntry>,
    total_uncompressed: &'a mut u64,
    name: Vec<u8>,
    local_header_offset: u32,
    crc: Crc,
    uncompressed: u64,
    remaining_budget: u64,
    encoder: Option<DeflateEncoder<CountingWriter<'a, W>>>,
}

impl<W: Write + Seek> ZipEntryWriter<'_, W> {
    fn write_all(&mut self, bytes: &[u8]) -> Result<(), AppError> {
        let next = self.uncompressed.saturating_add(bytes.len() as u64);
        if next > self.remaining_budget {
            return Err(invalid(
                "导出的内容超过了单次导出体积上限，请缩小导出范围或拆分成多次导出",
            ));
        }
        self.crc.update(bytes);
        self.uncompressed = next;
        let enc = self
            .encoder
            .as_mut()
            .ok_or_else(|| AppError::internal("ZIP 条目已关闭"))?;
        enc.write_all(bytes).map_err(io_err)
    }

    fn finish(mut self) -> Result<(), AppError> {
        let enc = self
            .encoder
            .take()
            .ok_or_else(|| AppError::internal("ZIP 条目已关闭"))?;
        let counting = enc.finish().map_err(io_err)?;
        let compressed = counting.written;
        let inner = counting.inner;

        let crc32 = self.crc.sum();
        let compressed_u32 = u32::try_from(compressed)
            .map_err(|_| invalid("导出的 XLSX 文件超过 4 GiB 标准 ZIP 上限"))?;
        let uncompressed_u32 = u32::try_from(self.uncompressed)
            .map_err(|_| invalid("导出的 XLSX 文件超过 4 GiB 标准 ZIP 上限"))?;

        let end_pos = inner.stream_position().map_err(io_err)?;
        inner
            .seek(SeekFrom::Start(u64::from(self.local_header_offset) + 14))
            .map_err(io_err)?;
        let mut patch = [0u8; 12];
        patch[0..4].copy_from_slice(&crc32.to_le_bytes());
        patch[4..8].copy_from_slice(&compressed_u32.to_le_bytes());
        patch[8..12].copy_from_slice(&uncompressed_u32.to_le_bytes());
        inner.write_all(&patch).map_err(io_err)?;
        inner.seek(SeekFrom::Start(end_pos)).map_err(io_err)?;

        *self.total_uncompressed = self.total_uncompressed.saturating_add(self.uncompressed);
        self.entries.push(CentralEntry {
            name: self.name,
            crc32,
            compressed_size: compressed_u32,
            uncompressed_size: uncompressed_u32,
            local_header_offset: self.local_header_offset,
        });
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// SpreadsheetML 辅助函数
// ---------------------------------------------------------------------------

/// 把 0 基列号转成 Excel 列标（`0 -> A`、`25 -> Z`、`26 -> AA`、`16383 -> XFD`）。
pub fn excel_col_ref(mut index: usize) -> String {
    let mut rev = Vec::with_capacity(4);
    loop {
        let rem = (index % 26) as u8;
        rev.push((b'A' + rem) as char);
        if index < 26 {
            break;
        }
        index = index / 26 - 1;
    }
    rev.into_iter().rev().collect()
}

/// 清理工作表名：去掉 Excel 禁止字符、非字符（`U+FFFE`/`U+FFFF`）与首尾空白/单引号，
/// 限制 31 个 UTF-16 单元，并避开保留名 `History`。
pub fn sanitize_sheet_name(raw: &str) -> String {
    let filtered: String = raw
        .chars()
        .filter(|&c| {
            !c.is_control()
                && !matches!(
                    c,
                    ':' | '\\' | '/' | '?' | '*' | '[' | ']' | '\u{FFFE}' | '\u{FFFF}'
                )
        })
        .collect();
    let trim_edges = |c: char| c.is_whitespace() || c == '\'';
    let trimmed = filtered.trim_matches(trim_edges);
    let mut out = String::new();
    let mut utf16 = 0usize;
    for ch in trimmed.chars() {
        let len = ch.len_utf16();
        if utf16 + len > MAX_SHEET_NAME_UTF16 {
            break;
        }
        out.push(ch);
        utf16 += len;
    }
    let out = out.trim_matches(trim_edges).to_string();
    if out.is_empty() || out.eq_ignore_ascii_case("history") {
        "Sheet1".to_string()
    } else {
        out
    }
}

/// 文本是否能无损存为 Excel IEEE 754 数值单元格：
/// - 合法有限十进制 JSON 数字；
/// - 有效数字不超过 15 位（避免 Excel 双精度抹尾）；
/// - 非零绝对值不低于 `f64::MIN_POSITIVE`（拒绝非规格化小数，避免被 Excel 刷成 0 或丢尾数）；
/// - 零值拒绝带指数写法（防 `0e9999999999` 超出 Excel 指数范围）。
pub fn fits_excel_number(text: &str) -> bool {
    if !super::export::looks_like_number(text) {
        return false;
    }
    let Ok(val) = text.parse::<f64>() else {
        return false;
    };
    if !val.is_finite() {
        return false;
    }
    let body = text.strip_prefix('-').unwrap_or(text);
    let mut parts = body.split(['e', 'E']);
    let mantissa = parts.next().unwrap_or(body);
    let has_exp = parts.next().is_some();
    let mut digits = String::with_capacity(mantissa.len());
    let mut has_dot = false;
    for ch in mantissa.chars() {
        if ch == '.' {
            has_dot = true;
        } else if ch.is_ascii_digit() {
            digits.push(ch);
        }
    }
    let stripped_leading = digits.trim_start_matches('0');
    if stripped_leading.is_empty() {
        // 值为 0（如 "0"、"0.00"）：拒绝带指数的零（如 "0e9999999999"）
        return !has_exp;
    }
    // 非零数字下溢成 0 或落入非规格化区间（< f64::MIN_POSITIVE）则不能无损写为数值
    if val == 0.0 || val.abs() < f64::MIN_POSITIVE {
        return false;
    }
    let significant = if has_dot {
        stripped_leading.trim_end_matches('0')
    } else {
        stripped_leading
    };
    significant.len() <= 15
}

/// 按 UTF-16 单元截断超长单元格文本（Excel 超过 32,767 UTF-16 单元会报工作簿损坏）。
/// 返回 `(是否发生截断, 截断后的切片)`。
fn clip_cell_text(text: &str) -> (bool, &str) {
    let mut utf16 = 0usize;
    for (byte_idx, ch) in text.char_indices() {
        let len = ch.len_utf16();
        if utf16 + len > MAX_XLSX_CELL_UTF16 {
            return (true, &text[..byte_idx]);
        }
        utf16 += len;
    }
    (false, text)
}

/// XML 1.0 + OOXML `ST_Xstring` 安全转义：
/// - XML 保留字符 `& < > " '` 转成实体；
/// - 非法 XML 1.0 控制字符（`0x00..=0x08`、`0x0B`、`0x0C`、`0x0E..=0x1F`、`\r`、`0xFFFE`、`0xFFFF`）
///   编成 OOXML 标准 `_xHHHH_`；
/// - 原文里字面量 `_xHHHH_` 同步转义为 `_x005F_xHHHH_`，保证读取端不会把原文误解码成控制字符。
pub fn escape_ooxml_text(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut chars = text.char_indices().peekable();
    while let Some((idx, ch)) = chars.next() {
        if ch == '_' && idx + 6 < bytes.len() && bytes[idx + 1] == b'x' && bytes[idx + 6] == b'_' {
            let hex = &bytes[idx + 2..idx + 6];
            if hex.iter().all(|b| b.is_ascii_hexdigit()) {
                out.push_str("_x005F_");
                continue;
            }
        }
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            '\r' => {
                // \r\n 规整成 \n；孤立 \r 编码成 _x000D_ 保留
                if chars.peek().is_some_and(|&(_, next)| next == '\n') {
                    continue;
                }
                out.push_str("_x000D_");
            }
            '\n' | '\t' => out.push(ch),
            c => {
                let code = c as u32;
                if code < 0x20 || code == 0xFFFE || code == 0xFFFF {
                    out.push_str(&format!("_x{code:04X}_"));
                } else {
                    out.push(c);
                }
            }
        }
    }
    out
}

fn escape_xml_attr(text: &str) -> String {
    escape_ooxml_text(text)
}

const CONTENT_TYPES_XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>
  <Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
  <Override PartName="/xl/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml"/>
</Types>"#;

const ROOT_RELS_XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>
</Relationships>"#;

const WORKBOOK_RELS_XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/>
</Relationships>"#;

const STYLES_XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <fonts count="2">
    <font><sz val="11"/><name val="Calibri"/></font>
    <font><b/><sz val="11"/><name val="Calibri"/></font>
  </fonts>
  <fills count="3">
    <fill><patternFill patternType="none"/></fill>
    <fill><patternFill patternType="gray125"/></fill>
    <fill><patternFill patternType="solid"><fgColor rgb="FFF2F4F7"/><bgColor indexed="64"/></patternFill></fill>
  </fills>
  <borders count="2">
    <border><left/><right/><top/><bottom/><diagonal/></border>
    <border><left/><right/><top/><bottom style="thin"><color rgb="FFD0D7DE"/></bottom><diagonal/></border>
  </borders>
  <cellStyleXfs count="1">
    <xf numFmtId="0" fontId="0" fillId="0" borderId="0"/>
  </cellStyleXfs>
  <cellXfs count="2">
    <xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0"/>
    <xf numFmtId="0" fontId="1" fillId="2" borderId="1" xfId="0" applyFont="1" applyFill="1" applyBorder="1"/>
  </cellXfs>
</styleSheet>"#;

// ---------------------------------------------------------------------------
// 流式 XLSX 写出器
// ---------------------------------------------------------------------------

pub struct XlsxFinish {
    pub rows: usize,
    pub truncated_cells: usize,
}

/// 流式把表头与数据行逐批写入标准 `.xlsx` 文件（零 `unsafe`、边写边压缩）。
pub struct StreamingXlsx<W: Write + Seek> {
    zip: ZipWriter<W>,
    sheet_name: String,
    columns: Vec<String>,
    col_widths: Vec<f64>,
    include_header: bool,
}

impl<W: Write + Seek> StreamingXlsx<W> {
    pub fn new(
        writer: W,
        sheet_name: &str,
        columns: Vec<String>,
        col_widths: Option<Vec<f64>>,
        include_header: bool,
        max_uncompressed: u64,
    ) -> Result<Self, AppError> {
        if columns.len() > MAX_XLSX_COLS {
            return Err(invalid(format!(
                "XLSX 最多支持 {MAX_XLSX_COLS} 列，当前共 {} 列；请改用 CSV / JSON / NDJSON",
                columns.len()
            )));
        }
        let widths = col_widths.unwrap_or_else(|| {
            columns
                .iter()
                .map(|c| {
                    let display = c
                        .chars()
                        .map(|ch| if ch.is_ascii() { 1.1 } else { 2.0 })
                        .sum::<f64>();
                    (display + 4.0).clamp(12.0, 42.0)
                })
                .collect()
        });
        Ok(Self {
            zip: ZipWriter::new(writer, max_uncompressed),
            sheet_name: sanitize_sheet_name(sheet_name),
            columns,
            col_widths: widths,
            include_header,
        })
    }

    /// 驱动回调逐批喂入行数据并流式写出完整 `.xlsx`，结束返回字节数与截断统计。
    pub fn write_with<F>(mut self, feed: F) -> Result<XlsxFinish, AppError>
    where
        F: FnOnce(&mut XlsxSheetSink<'_, W>) -> Result<(), AppError>,
    {
        self.zip
            .write_stored_entry("[Content_Types].xml", CONTENT_TYPES_XML.as_bytes())?;
        self.zip
            .write_stored_entry("_rels/.rels", ROOT_RELS_XML.as_bytes())?;
        let workbook_xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets>
    <sheet name="{}" sheetId="1" r:id="rId1"/>
  </sheets>
</workbook>"#,
            escape_xml_attr(&self.sheet_name)
        );
        self.zip
            .write_stored_entry("xl/workbook.xml", workbook_xml.as_bytes())?;
        self.zip
            .write_stored_entry("xl/_rels/workbook.xml.rels", WORKBOOK_RELS_XML.as_bytes())?;
        self.zip
            .write_stored_entry("xl/styles.xml", STYLES_XML.as_bytes())?;

        let col_refs: Vec<String> = (0..self.columns.len()).map(excel_col_ref).collect();
        let (rows, truncated_cells) = {
            let mut entry = self.zip.start_entry("xl/worksheets/sheet1.xml")?;
            let mut preamble = String::with_capacity(512);
            preamble.push_str(
                r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">"#,
            );
            if self.include_header && !self.columns.is_empty() {
                preamble.push_str(
                    r#"<sheetViews><sheetView tabSelected="1" workbookViewId="0"><pane ySplit="1" topLeftCell="A2" activePane="bottomLeft" state="frozen"/></sheetView></sheetViews>"#,
                );
            }
            if !self.col_widths.is_empty() {
                preamble.push_str("<cols>");
                for (idx, w) in self.col_widths.iter().enumerate() {
                    let col_num = idx + 1;
                    preamble.push_str(&format!(
                        r#"<col min="{col_num}" max="{col_num}" width="{w:.1}" customWidth="1"/>"#
                    ));
                }
                preamble.push_str("</cols>");
            }
            preamble.push_str("<sheetData>");
            entry.write_all(preamble.as_bytes())?;

            let mut sink = XlsxSheetSink {
                entry,
                col_refs: &col_refs,
                excel_row: 0,
                data_rows: 0,
                truncated_cells: 0,
                line_buf: String::with_capacity(512),
            };
            if self.include_header && !self.columns.is_empty() {
                sink.write_header_row(&self.columns)?;
            }
            feed(&mut sink)?;
            sink.entry.write_all(b"</sheetData></worksheet>")?;
            let stats = (sink.data_rows, sink.truncated_cells);
            sink.entry.finish()?;
            stats
        };

        let _bytes = self.zip.finish()?;
        Ok(XlsxFinish {
            rows,
            truncated_cells,
        })
    }
}

pub struct XlsxSheetSink<'a, W: Write + Seek> {
    entry: ZipEntryWriter<'a, W>,
    col_refs: &'a [String],
    excel_row: usize,
    data_rows: usize,
    truncated_cells: usize,
    line_buf: String,
}

impl<W: Write + Seek> XlsxSheetSink<'_, W> {
    fn write_header_row(&mut self, columns: &[String]) -> Result<(), AppError> {
        self.excel_row += 1;
        self.line_buf.clear();
        self.line_buf.push_str("<row r=\"1\">");
        for (idx, name) in columns.iter().enumerate() {
            let (clipped, slice) = clip_cell_text(name);
            if clipped {
                self.truncated_cells += 1;
            }
            let r = self.col_refs.get(idx).map(String::as_str).unwrap_or("A");
            self.line_buf.push_str("<c r=\"");
            self.line_buf.push_str(r);
            self.line_buf
                .push_str("1\" s=\"1\" t=\"inlineStr\"><is><t xml:space=\"preserve\">");
            self.line_buf.push_str(&escape_ooxml_text(slice));
            self.line_buf.push_str("</t></is></c>");
        }
        self.line_buf.push_str("</row>");
        self.entry.write_all(self.line_buf.as_bytes())
    }

    pub fn write_row(&mut self, cells: &[DbCell]) -> Result<(), AppError> {
        if self.excel_row >= MAX_XLSX_ROWS {
            return Err(invalid(format!(
                "XLSX 单个工作表最多容纳 {MAX_XLSX_ROWS} 行（含表头）；请改用 CSV / JSON / NDJSON 导出更大数据集"
            )));
        }
        self.excel_row += 1;
        self.data_rows += 1;
        let row_num = self.excel_row;
        self.line_buf.clear();
        self.line_buf.push_str("<row r=\"");
        self.line_buf.push_str(&row_num.to_string());
        self.line_buf.push_str("\">");
        for (idx, cell) in cells.iter().enumerate() {
            if idx >= self.col_refs.len() {
                break;
            }
            let Some(text) = cell.value.as_deref() else {
                continue;
            };
            if cell.kind == CellKind::Null {
                continue;
            }
            let col = &self.col_refs[idx];
            match cell.kind {
                CellKind::Bool => match text.to_ascii_lowercase().as_str() {
                    "t" | "true" | "1" | "y" | "yes" => {
                        self.line_buf.push_str("<c r=\"");
                        self.line_buf.push_str(col);
                        self.line_buf.push_str(&row_num.to_string());
                        self.line_buf.push_str("\" t=\"b\"><v>1</v></c>");
                    }
                    "f" | "false" | "0" | "n" | "no" => {
                        self.line_buf.push_str("<c r=\"");
                        self.line_buf.push_str(col);
                        self.line_buf.push_str(&row_num.to_string());
                        self.line_buf.push_str("\" t=\"b\"><v>0</v></c>");
                    }
                    _ => self.push_inline_str(col, row_num, text),
                },
                CellKind::Int | CellKind::Uint | CellKind::Float | CellKind::Numeric => {
                    if fits_excel_number(text) {
                        self.line_buf.push_str("<c r=\"");
                        self.line_buf.push_str(col);
                        self.line_buf.push_str(&row_num.to_string());
                        self.line_buf.push_str("\" t=\"n\"><v>");
                        self.line_buf.push_str(text);
                        self.line_buf.push_str("</v></c>");
                    } else {
                        self.push_inline_str(col, row_num, text);
                    }
                }
                _ => self.push_inline_str(col, row_num, text),
            }
        }
        self.line_buf.push_str("</row>");
        self.entry.write_all(self.line_buf.as_bytes())
    }

    fn push_inline_str(&mut self, col: &str, row_num: usize, text: &str) {
        let (clipped, slice) = clip_cell_text(text);
        if clipped {
            self.truncated_cells += 1;
        }
        self.line_buf.push_str("<c r=\"");
        self.line_buf.push_str(col);
        self.line_buf.push_str(&row_num.to_string());
        self.line_buf
            .push_str("\" t=\"inlineStr\"><is><t xml:space=\"preserve\">");
        self.line_buf.push_str(&escape_ooxml_text(slice));
        self.line_buf.push_str("</t></is></c>");
    }
}
