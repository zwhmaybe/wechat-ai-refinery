//! Office Open XML 只提取正文节点，避免把关系、样式或内部路径当作正文。
use quick_xml::{
    events::{BytesStart, Event},
    Reader,
};
use std::{
    collections::HashMap,
    io::{Read, Seek},
};
use zip::ZipArchive;

const XML_LIMIT: u64 = 32 * 1024 * 1024;
const OUTPUT_LIMIT: usize = 256 * 1024;

fn part<R: Read + Seek>(zip: &mut ZipArchive<R>, name: &str) -> Option<String> {
    let file = zip.by_name(name).ok()?;
    if file.size() > XML_LIMIT {
        return None;
    }
    let mut xml = String::new();
    file.take(XML_LIMIT + 1).read_to_string(&mut xml).ok()?;
    (xml.len() <= XML_LIMIT as usize).then_some(xml)
}

fn attribute(tag: &BytesStart<'_>, key: &str) -> Option<String> {
    let a = tag
        .attributes()
        .flatten()
        .find(|a| a.key.local_name().as_ref() == key)?;
    Some(a.normalized_value(Default::default()).ok()?.into_owned())
}

fn reader(xml: &str) -> Reader<&[u8]> {
    let mut r = Reader::from_str(xml);
    r.config_mut().expand_empty_elements = true;
    r
}

// GeneralRef 是独立事件。只解一层，保留 CDATA 和作者有意写下的 &amp;quot;。
fn text_node(r: &mut Reader<&[u8]>) -> Option<String> {
    let mut value = String::new();
    loop {
        match r.read_event().ok()? {
            Event::Text(t) => value.push_str(&t.xml10_content()),
            Event::CData(t) => value.push_str(&t.xml10_content()),
            Event::GeneralRef(reference) => {
                if let Some(c) = reference.resolve_char_ref().ok()? {
                    value.push(c);
                } else {
                    let name = reference.xml10_content();
                    if let Some(s) = quick_xml::escape::resolve_predefined_entity(&name) {
                        value.push_str(s);
                    } else {
                        value.push_str(&format!("&{name};"));
                    }
                }
            }
            Event::End(_) => return Some(value),
            Event::Eof | Event::Start(_) => return None,
            _ => {}
        }
    }
}

fn paragraphs(xml: &str) -> Option<String> {
    let mut r = reader(xml);
    let mut out = String::new();
    while out.len() < OUTPUT_LIMIT {
        match r.read_event().ok()? {
            Event::Start(e) => match e.local_name().as_ref() {
                "t" => out.push_str(&text_node(&mut r)?),
                "tab" => out.push('\t'),
                "br" | "cr" => out.push('\n'),
                _ => {}
            },
            Event::End(e) if e.local_name().as_ref() == "p" => out.push('\n'),
            Event::Eof => break,
            _ => {}
        }
    }
    super::readable(out)
}

fn shared_strings(xml: &str) -> Option<Vec<String>> {
    let mut r = reader(xml);
    let mut strings = Vec::new();
    let mut value = String::new();
    loop {
        match r.read_event().ok()? {
            Event::Start(e) if e.local_name().as_ref() == "t" => {
                value.push_str(&text_node(&mut r)?)
            }
            Event::Start(e) if e.local_name().as_ref() == "rPh" => {
                r.read_to_end(e.name()).ok()?;
            }
            Event::End(e) if e.local_name().as_ref() == "si" => {
                strings.push(std::mem::take(&mut value))
            }
            Event::Eof => return Some(strings),
            _ => {}
        }
    }
}

fn column(reference: &str) -> Option<usize> {
    let mut col = 0usize;
    for c in reference.bytes().take_while(u8::is_ascii_alphabetic) {
        col = col * 26 + usize::from(c.to_ascii_uppercase() - b'A' + 1);
        if col > 16384 {
            return None;
        }
    }
    col.checked_sub(1)
}

fn cell(r: &mut Reader<&[u8]>, kind: &str, shared: &[String]) -> Option<String> {
    let mut value = String::new();
    let mut formula = String::new();
    loop {
        match r.read_event().ok()? {
            Event::Start(e) => match e.local_name().as_ref() {
                "v" | "t" => value.push_str(&text_node(r)?),
                "f" => formula = text_node(r)?,
                "rPh" => {
                    r.read_to_end(e.name()).ok()?;
                }
                _ => {}
            },
            Event::End(e) if e.local_name().as_ref() == "c" => break,
            Event::Eof => return None,
            _ => {}
        }
    }
    if value.is_empty() && !formula.is_empty() {
        value = format!("={formula}");
    } else if kind == "s" && !value.is_empty() {
        value = shared.get(value.trim().parse::<usize>().ok()?)?.clone();
    } else if kind == "b" {
        value = match value.as_str() {
            "1" => "TRUE".into(),
            "0" => "FALSE".into(),
            _ => value,
        };
    }
    // 单元格自身的换行不能打乱 TSV 行列。
    Some(value.replace(['\t', '\n', '\r'], " "))
}

fn worksheet(xml: &str, shared: &[String]) -> Option<String> {
    let mut r = reader(xml);
    let mut out = String::new();
    let mut row = Vec::new();
    let mut row_bytes = 0;
    while out.len() < OUTPUT_LIMIT {
        match r.read_event().ok()? {
            Event::Start(e) if e.local_name().as_ref() == "c" => {
                let col = attribute(&e, "r")
                    .and_then(|v| column(&v))
                    .unwrap_or(row.len());
                let value = cell(&mut r, &attribute(&e, "t").unwrap_or_default(), shared)?;
                if col >= 16384 {
                    return None;
                }
                if row.len() <= col {
                    row.resize(col + 1, String::new());
                }
                row_bytes += value.len();
                row[col] = value;
                if row_bytes >= OUTPUT_LIMIT {
                    out.push_str(&row.join("\t"));
                    break;
                }
            }
            Event::End(e) if e.local_name().as_ref() == "row" => {
                if row_bytes > 0 {
                    out.push_str(&row.join("\t"));
                    out.push('\n');
                }
                row.clear();
                row_bytes = 0;
            }
            Event::Eof => break,
            _ => {}
        }
    }
    super::readable(out)
}

fn numbered_parts<R: Read + Seek>(zip: &ZipArchive<R>, prefix: &str) -> Vec<(usize, String)> {
    let mut parts: Vec<_> = zip
        .file_names()
        .filter_map(|name| {
            let n = name
                .strip_prefix(prefix)?
                .strip_suffix(".xml")?
                .parse::<usize>()
                .ok()?;
            Some((n, name.to_owned()))
        })
        .collect();
    parts.sort_by_key(|(n, _)| *n);
    parts
}

fn sheets<R: Read + Seek>(zip: &mut ZipArchive<R>) -> Option<Vec<(String, String)>> {
    let rels = part(zip, "xl/_rels/workbook.xml.rels").unwrap_or_default();
    let mut targets = HashMap::new();
    let mut r = reader(&rels);
    loop {
        match r.read_event().ok()? {
            Event::Start(e) if e.local_name().as_ref() == "Relationship" => {
                let target = attribute(&e, "Target")?;
                let path = target.trim_start_matches('/').trim_start_matches("xl/");
                if path.starts_with("worksheets/") {
                    targets.insert(attribute(&e, "Id")?, format!("xl/{path}"));
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    let book = part(zip, "xl/workbook.xml").unwrap_or_default();
    let mut r = reader(&book);
    let mut sheets = Vec::new();
    loop {
        match r.read_event().ok()? {
            Event::Start(e) if e.local_name().as_ref() == "sheet" => {
                let n = sheets.len() + 1;
                let name = attribute(&e, "name").unwrap_or_else(|| format!("表 {n}"));
                let key = attribute(&e, "id").unwrap_or_default();
                let path = targets
                    .get(&key)
                    .cloned()
                    .unwrap_or_else(|| format!("xl/worksheets/sheet{n}.xml"));
                sheets.push((name, path));
            }
            Event::Eof => break,
            _ => {}
        }
    }
    if sheets.is_empty() {
        sheets = numbered_parts(zip, "xl/worksheets/sheet")
            .into_iter()
            .map(|(n, path)| (format!("表 {n}"), path))
            .collect();
    }
    Some(sheets)
}

pub(super) fn extract<R: Read + Seek>(zip: &mut ZipArchive<R>, ext: &str) -> Option<String> {
    let mut out = String::new();
    match ext {
        "docx" => return paragraphs(&part(zip, "word/document.xml")?),
        "pptx" => {
            for (n, path) in numbered_parts(zip, "ppt/slides/slide") {
                if let Some(s) = part(zip, &path).and_then(|xml| paragraphs(&xml)) {
                    out.push_str(&format!("===== 第 {n} 页 =====\n{s}\n"));
                }
                if out.len() >= OUTPUT_LIMIT {
                    break;
                }
            }
        }
        "xlsx" | "xlsm" => {
            let shared = match part(zip, "xl/sharedStrings.xml") {
                Some(xml) => shared_strings(&xml)?,
                None => vec![],
            };
            for (name, path) in sheets(zip)? {
                if let Some(s) = part(zip, &path).and_then(|xml| worksheet(&xml, &shared)) {
                    out.push_str(&format!("===== 工作表：{name} =====\n{s}\n"));
                }
                if out.len() >= OUTPUT_LIMIT {
                    break;
                }
            }
        }
        _ => return None,
    }
    super::readable(out)
}
