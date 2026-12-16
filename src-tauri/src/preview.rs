//! 提炼与预览共用的附件正文。压缩包条目只在内存中解析，不写临时文件。
mod office;
#[cfg(test)]
mod tests;

use encoding_rs::{DecoderResult, Encoding, GB18030, UTF_16BE, UTF_16LE, UTF_8};
use std::{
    fs::File,
    io::{Cursor, Read, Seek},
    path::Path,
};
use zip::ZipArchive;

const TEXT_LIMIT: usize = 256 * 1024;
const ENTRY_LIMIT: u64 = 32 * 1024 * 1024;

fn extension(path: &Path) -> String {
    path.extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
}

fn office_type(ext: &str) -> bool {
    matches!(ext, "docx" | "xlsx" | "xlsm" | "pptx")
}

pub(crate) fn text_type(ext: &str) -> bool {
    matches!(
        ext,
        "txt"
            | "md"
            | "csv"
            | "tsv"
            | "json"
            | "xml"
            | "html"
            | "htm"
            | "css"
            | "yml"
            | "yaml"
            | "log"
            | "sql"
            | "py"
            | "js"
            | "ts"
            | "rs"
            | "go"
            | "java"
            | "c"
            | "cpp"
            | "h"
            | "bat"
            | "sh"
            | "ini"
            | "toml"
    )
}

pub(crate) fn supported(ext: &str) -> bool {
    office_type(ext) || text_type(ext) || matches!(ext, "pdf" | "zip" | "xls")
}

fn readable(s: String) -> Option<String> {
    if s.trim().is_empty()
        || s.chars()
            .any(|c| c == '\u{fffd}' || c.is_control() && !matches!(c, '\r' | '\n' | '\t' | '\x0c'))
    {
        return None;
    }
    Some(s)
}

fn decode(data: &[u8], enc: &'static Encoding, complete: bool) -> Option<String> {
    let mut d = enc.new_decoder_without_bom_handling();
    let mut text = String::with_capacity(d.max_utf8_buffer_length_without_replacement(data.len())?);
    // 按字节截取的预览允许末尾半个字符留在解码器里，完整文件则严格校验。
    match d
        .decode_to_string_without_replacement(data, &mut text, complete)
        .0
    {
        DecoderResult::InputEmpty => Some(text),
        _ => None,
    }
}

fn decoded_text(data: &[u8], known: bool, truncated: bool) -> Option<String> {
    let text = if let Some((enc, bom)) = Encoding::for_bom(data) {
        decode(&data[bom..], enc, !truncated)?
    } else if known && data.contains(&0) {
        // 没有 BOM 的 UTF-16 只有在零字节明显集中于单侧时才尝试。
        let pairs = data.chunks_exact(2).take(4096);
        let n = pairs.len();
        let le = pairs.clone().filter(|x| x[1] == 0).count();
        let be = pairs.filter(|x| x[0] == 0).count();
        if le.max(be) * 5 < n || le.max(be) <= le.min(be) * 4 {
            return None;
        }
        decode(data, if le > be { UTF_16LE } else { UTF_16BE }, !truncated)?
    } else if let Some(s) = decode(data, UTF_8, !truncated) {
        s
    } else if known {
        decode(data, GB18030, !truncated)?
    } else {
        return None;
    };
    Some(text)
}

/// 原件查看只解码字节，不过滤标签、不套用提炼长度上限。
pub(crate) fn original_text(data: &[u8]) -> Option<String> {
    decoded_text(data, true, false).filter(|s| !s.contains('\0'))
}

fn text_content(data: &[u8], ext: &str, truncated: bool) -> Option<String> {
    let text = readable(decoded_text(data, text_type(ext), truncated)?)?;
    if matches!(ext, "html" | "htm") {
        let doc = dom_query::Document::from(text.as_str());
        doc.select("script, style, noscript, template, head")
            .remove();
        return readable(doc.select("body").formatted_text().replace('\u{a0}', " "));
    }
    if ext == "xml" {
        return Some(
            quick_xml::escape::unescape(&text)
                .map(|s| s.into_owned())
                .unwrap_or(text),
        );
    }
    Some(text)
}

fn read_text(mut file: impl Read, ext: &str) -> Option<String> {
    let mut data = Vec::new();
    (&mut file)
        .take(TEXT_LIMIT as u64 + 1)
        .read_to_end(&mut data)
        .ok()?;
    text_content(
        &data[..data.len().min(TEXT_LIMIT)],
        ext,
        data.len() > TEXT_LIMIT,
    )
}

pub fn preview_text_file(path: &Path) -> Option<String> {
    let ext = extension(path);
    if !text_type(&ext) {
        return None;
    }
    read_text(File::open(path).ok()?, &ext)
}

pub fn preview_office_file(path: &Path) -> Option<String> {
    let ext = extension(path);
    if !office_type(&ext) {
        return None;
    }
    office::extract(&mut ZipArchive::new(File::open(path).ok()?).ok()?, &ext)
}

fn pdf_text(extract: impl FnOnce() -> Result<String, pdf_extract::OutputError>) -> Option<String> {
    // 部分 PDF 字体会触发 pdf-extract 的断言，避免影响同包其他附件。
    let text = std::panic::catch_unwind(std::panic::AssertUnwindSafe(extract))
        .ok()?
        .ok()?;
    readable(text.replace('\x0c', "\n"))
}

pub fn preview_pdf_file(path: &Path) -> Option<String> {
    if extension(path) != "pdf" {
        return None;
    }
    pdf_text(|| pdf_extract::extract_text(path))
}

fn zip_name(raw: &[u8], fallback: &str) -> String {
    std::str::from_utf8(raw)
        .map(str::to_owned)
        .ok()
        .or_else(|| decode(raw, GB18030, true))
        .unwrap_or_else(|| fallback.to_owned())
}

fn entry_content(mut entry: impl Read, ext: &str) -> Option<String> {
    if ext == "zip" || crate::media::is_media_attachment(ext) {
        return None;
    }
    let mut header = [0; 4];
    let n = entry.read(&mut header).ok()?;
    let magic = &header[..n];
    let stream = magic.chain(entry);
    if office_type(ext) || ext == "pdf" || magic == b"%PDF" {
        let mut data = Vec::new();
        stream.take(ENTRY_LIMIT + 1).read_to_end(&mut data).ok()?;
        if data.len() as u64 > ENTRY_LIMIT {
            return None;
        }
        if office_type(ext) {
            return office::extract(&mut ZipArchive::new(Cursor::new(data)).ok()?, ext);
        }
        return pdf_text(|| pdf_extract::extract_text_from_mem(&data));
    }
    if magic.starts_with(b"PK") {
        return None;
    }
    read_text(stream, ext)
}

fn zip_content<R: Read + Seek>(mut zip: ZipArchive<R>) -> Option<String> {
    // 改名的 Office 容器也走专用解析。解析失败时不要输出内部 XML 清单。
    for (marker, ext) in [
        ("word/document.xml", "docx"),
        ("xl/workbook.xml", "xlsx"),
        ("ppt/presentation.xml", "pptx"),
    ] {
        if zip.index_for_name(marker).is_some() {
            return office::extract(&mut zip, ext);
        }
    }
    let mut out = String::new();
    let mut skipped = Vec::new();
    let mut remaining = 16000;
    for i in 0..zip.len().min(1024) {
        if remaining == 0 {
            break;
        }
        let Ok(entry) = zip.by_index(i) else { continue };
        if entry.is_dir() || entry.size() == 0 || entry.name().contains("__MACOSX") {
            continue;
        }
        let name = zip_name(entry.name_raw(), entry.name());
        let ext = extension(Path::new(&name));
        if let Some(text) = entry_content(entry, &ext) {
            let section = format!(
                "===== {name} =====\n{}\n",
                text.chars().take(3000).collect::<String>()
            );
            out.extend(section.chars().take(remaining));
            remaining = remaining.saturating_sub(section.chars().count());
        } else if skipped.len() < 12 {
            skipped.push(name);
        }
    }
    if out.is_empty() {
        return None;
    }
    if !skipped.is_empty() {
        out.push_str(&format!(
            "\n===== 未提取正文的条目 =====\n{}\n",
            skipped.join("、")
        ));
    }
    Some(out)
}

pub fn preview_zip_file(path: &Path) -> Option<String> {
    if extension(path) != "zip" {
        return None;
    }
    zip_content(ZipArchive::new(File::open(path).ok()?).ok()?)
}

/// 旧版 Excel（BIFF/.xls）正文：用 calamine 读全部 sheet 的单元格文本
fn preview_xls_file(path: &Path) -> Option<String> {
    use calamine::{open_workbook_auto, Reader};
    let mut wb = open_workbook_auto(path).ok()?;
    let mut out = String::new();
    let names: Vec<String> = wb.sheet_names().to_owned();
    for sheet in names {
        if let Ok(range) = wb.worksheet_range(&sheet) {
            let mut rows_txt = String::new();
            for row in range.rows() {
                let cells: Vec<String> = row
                    .iter()
                    .map(cell_text)
                    .filter(|s| !s.is_empty())
                    .collect();
                if !cells.is_empty() {
                    rows_txt.push_str(&cells.join(" | "));
                    rows_txt.push('\n');
                }
                if rows_txt.chars().count() > 20000 {
                    break;
                }
            }
            if !rows_txt.trim().is_empty() {
                out.push_str(&format!("=== Sheet: {} ===\n{}", sheet, rows_txt));
            }
        }
    }
    if out.trim().is_empty() {
        None
    } else {
        Some(out)
    }
}

fn cell_text(c: &calamine::Data) -> String {
    use calamine::Data;
    match c {
        Data::Empty => String::new(),
        Data::String(s) => s.trim().replace(['\n', '\r'], " "),
        Data::Float(f) => {
            if (f.fract()).abs() < 1e-9 {
                format!("{}", *f as i64)
            } else {
                format!("{f}")
            }
        }
        Data::Int(i) => i.to_string(),
        Data::Bool(b) => b.to_string(),
        other => other.to_string().trim().replace(['\n', '\r'], " "),
    }
}

pub fn preview_any_file(path: &Path) -> Option<String> {
    let ext = extension(path);
    if ext == "xls" {
        return preview_xls_file(path);
    }
    if office_type(&ext) {
        return preview_office_file(path);
    }
    if ext == "pdf" {
        return preview_pdf_file(path);
    }
    if ext == "zip" {
        return preview_zip_file(path);
    }
    if crate::media::is_media_attachment(&ext) {
        return None;
    }
    let mut file = File::open(path).ok()?;
    let mut head = [0; 4];
    let n = file.read(&mut head).ok()?;
    file.rewind().ok()?;
    match &head[..n] {
        b"%PDF" => pdf_text(|| pdf_extract::extract_text(path)),
        b"PK\x03\x04" => zip_content(ZipArchive::new(file).ok()?),
        _ => read_text(file, &ext),
    }
}
