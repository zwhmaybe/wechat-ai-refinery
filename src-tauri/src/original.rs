//! 原文件查看独立于 AI 的正文提取。HTML 附件只给隔离的预览框使用。
#[cfg(test)]
mod tests;

use crate::{media, preview};
use base64::Engine;
use regex::Regex;
use serde::Serialize;
use std::{
    fs::File,
    io::Read,
    path::{Path, PathBuf},
};

// 过大的文件交给系统打开，不返回截断的网页或文本。
const INLINE_LIMIT: usize = 32 * 1024 * 1024;

#[derive(Serialize)]
pub(crate) struct Original {
    value: String,
    incomplete: bool,
}

fn read_bytes(path: &Path, limit: usize) -> Option<Vec<u8>> {
    let file = File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > limit as u64 {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() <= limit).then_some(bytes)
}

struct Resources {
    root: PathBuf,
    remaining: usize,
    urls: Regex,
    incomplete: bool,
}

impl Resources {
    fn resource(&mut self, dir: &Path, url: &str, kind: &str) -> Option<String> {
        let raw = url.trim().split(['?', '#']).next()?;
        let name = percent_encoding::percent_decode_str(raw)
            .decode_utf8()
            .ok()?;
        if name.is_empty() || name.contains([':', '\\', '\0']) || name.starts_with('/') {
            return None;
        }
        let path = dir.join(name.as_ref()).canonicalize().ok()?;
        if !path.starts_with(&self.root) {
            return None;
        }
        let ext = path.extension()?.to_str()?.to_ascii_lowercase();
        let mime = match (kind, ext.as_str()) {
            ("css", "css") => "text/css;charset=utf-8",
            ("script", "js" | "mjs") => "text/javascript;charset=utf-8",
            ("image", "png") => "image/png",
            ("image", "jpg" | "jpeg") => "image/jpeg",
            ("image", "gif") => "image/gif",
            ("image", "webp") => "image/webp",
            ("image", "avif") => "image/avif",
            ("image", "svg") => "image/svg+xml",
            ("image", "ico") => "image/x-icon",
            ("image", "woff") => "font/woff",
            ("image", "woff2") => "font/woff2",
            ("image", "ttf") => "font/ttf",
            ("image", "otf") => "font/otf",
            _ => return None,
        };
        let mut bytes = read_bytes(&path, self.remaining)?;
        self.remaining -= bytes.len();
        if kind == "css" || kind == "script" {
            let text = preview::original_text(&bytes)?;
            bytes = if kind == "css" {
                self.styles(path.parent()?, &text).into_bytes()
            } else {
                text.into_bytes()
            };
        }
        let data = base64::engine::general_purpose::STANDARD.encode(bytes);
        Some(format!("data:{mime};base64,{data}"))
    }

    fn replace(&mut self, dir: &Path, url: &str, kind: &str) -> Option<String> {
        if url.trim().starts_with(['#', '\0'])
            || url.trim().is_empty()
            || url.trim_start().starts_with("data:")
        {
            return None;
        }
        let result = self.resource(dir, url, kind);
        if result.is_none() {
            self.incomplete = true;
        }
        result
    }

    fn styles(&mut self, dir: &Path, text: &str) -> String {
        let urls = self.urls.clone();
        urls.replace_all(text, |m: &regex::Captures<'_>| {
            self.replace(dir, m[1].trim(), "image")
                .map(|url| format!("url(\"{url}\")"))
                .unwrap_or_else(|| m[0].to_string())
        })
        .into_owned()
    }
}

fn html_document(path: &Path, text: &str) -> Option<Original> {
    let dir = path.parent()?.canonicalize().ok()?;
    let mut files = Resources {
        root: dir.clone(),
        remaining: INLINE_LIMIT,
        incomplete: false,
        urls: Regex::new(r#"(?i)url\(\s*['"]?([^'"()]+)['"]?\s*\)"#).ok()?,
    };
    let doc = dom_query::Document::from(text);
    doc.select("base, meta[http-equiv=refresh i]").remove();
    // 页面不继承主窗口权限，也不通过外链加载脚本、提交表单或访问其他附件。
    doc.select("head").prepend_html(r#"<meta http-equiv="Content-Security-Policy" content="default-src 'none'; base-uri 'none'; form-action 'none'; script-src 'unsafe-inline' data:; style-src 'unsafe-inline' data:; img-src data: blob:; font-src data:; media-src data: blob:">"#);
    for (selector, attr, kind) in [
        ("link[rel~=stylesheet i][href]", "href", "css"),
        ("script[src]", "src", "script"),
        ("img[src], picture source[src]", "src", "image"),
        ("video[poster]", "poster", "image"),
    ] {
        for node in doc.select(selector).iter() {
            if let Some(url) = node.attr(attr) {
                if let Some(value) = files.replace(&dir, &url, kind) {
                    node.set_attr(attr, &value);
                }
            }
        }
    }
    for node in doc.select("style").iter() {
        let css = node.text();
        let value = files.styles(&dir, &css);
        if value != css.as_ref() {
            node.set_text(&value);
        }
    }
    for node in doc.select("[style]").iter() {
        if let Some(css) = node.attr("style") {
            let value = files.styles(&dir, &css);
            if value != css.as_ref() {
                node.set_attr("style", &value);
            }
        }
    }
    Some(Original {
        value: doc.html().to_string(),
        incomplete: files.incomplete,
    })
}

fn resolve(db: &str, name: &str, size: Option<u64>, ts: Option<i64>) -> Result<PathBuf, String> {
    media::find_attachment(Path::new(db), name, size, ts)
        .ok_or_else(|| format!("本地未找到可明确匹配的「{name}」，请确认该附件已下载。"))
}

fn read_original(path: &Path) -> Result<Original, String> {
    let ext = extension(path);
    if !preview::text_type(&ext) {
        return Err("该格式请使用本机应用打开。".into());
    }
    let data =
        read_bytes(path, INLINE_LIMIT).ok_or("文件过大或不可读，请点「打开原件」查看完整内容。")?;
    let text = preview::original_text(&data).ok_or("未识别文本编码，请用本机应用查看原件。")?;
    if matches!(ext.as_str(), "html" | "htm") {
        html_document(path, &text).ok_or_else(|| "网页预览失败，请点「打开原件」。".into())
    } else {
        Ok(Original {
            value: text,
            incomplete: false,
        })
    }
}

fn extension(path: &Path) -> String {
    path.extension()
        .and_then(|x| x.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
}

pub(crate) fn can_open(path: &Path) -> bool {
    let ext = extension(path);
    media::is_media_attachment(&ext)
        || matches!(
            ext.as_str(),
            "html"
                | "htm"
                | "pdf"
                | "doc"
                | "docx"
                | "docm"
                | "rtf"
                | "wps"
                | "xls"
                | "xlsx"
                | "xlsm"
                | "xlsb"
                | "et"
                | "ppt"
                | "pptx"
                | "pptm"
                | "pps"
                | "ppsx"
                | "dps"
                | "odt"
                | "ods"
                | "odp"
                | "zip"
                | "rar"
                | "7z"
                | "tar"
                | "gz"
                | "txt"
                | "md"
                | "log"
                | "csv"
                | "tsv"
                | "json"
                | "xml"
                | "yaml"
                | "yml"
                | "svg"
                | "tif"
                | "tiff"
                | "heic"
                | "mkv"
                | "avi"
                | "wmv"
                | "amr"
                | "silk"
        )
}

#[tauri::command]
pub(crate) async fn read_attachment(
    db_storage: String,
    file_name: String,
    media_length: Option<u64>,
    file_ts: Option<i64>,
) -> Result<Original, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let path = resolve(&db_storage, &file_name, media_length, file_ts)?;
        read_original(&path)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub(crate) async fn attachment_action(
    db_storage: String,
    file_name: String,
    media_length: Option<u64>,
    file_ts: Option<i64>,
    reveal: bool,
) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let path = resolve(&db_storage, &file_name, media_length, file_ts)?;
        if reveal {
            return tauri_plugin_opener::reveal_item_in_dir(path).map_err(|e| e.to_string());
        }
        if !can_open(&path) {
            return Err("请点「定位」后用本地编辑器查看。".into());
        }
        tauri_plugin_opener::open_path(path, None::<&str>)
            .map_err(|e| format!("系统未能打开原件，请点「定位」选择程序。{e}"))
    })
    .await
    .map_err(|e| e.to_string())?
}
