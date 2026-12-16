// 多模态提炼上下文采集：图片字节 / 视频帧 / 文件正文 / 链接正文
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use tauri::AppHandle;
use tauri::Emitter;

use crate::{db, media};

/// 提炼取消标记（前端「停止」按钮 + cancel_refine 命令置位）
pub static REFINE_CANCELLED: AtomicBool = AtomicBool::new(false);

#[inline]
pub fn cancelled() -> bool {
    REFINE_CANCELLED.load(Ordering::Relaxed)
}

/// 多模态分析的系统提示（强调真实分析非文本内容）
pub const MULTIMODAL_GUIDE: &str = "\n\n【重要】本次请求包含非文本内容的真实内容：\n1. 附带图片（微信图片原图、视频封面帧）作为视觉输入一并提供 —— 请**看图分析**：识别画面中的文字、表格、截图内容、场景，不要只统计数量；\n2. 文件正文（xlsx/docx/pptx/文本）已提取成文本附后 —— 请分析文件里的实际数据与结论；\n3. 链接已抓取网页正文 —— 请点评链接内容与本次会话话题的关联。\n必须把上述内容与文字消息结合分析，禁止只写「有 N 张图片/N 个文件」这类统计式描述。";

pub const MAX_FILE_CHARS: usize = 6000;

/// 会话类型的中文名。侧栏、进度和提示词共用同一套说法。
pub fn kind_label(kind: &str) -> &'static str {
    match kind {
        "group" => "群聊",
        "official" => "公众号",
        "service" => "服务号",
        _ => "私聊",
    }
}

/// 按会话类型给出提炼侧重，避免把一对一私聊整理成群会议纪要。
pub fn kind_hint(kind: &str) -> &'static str {
    match kind {
        "group" => {
            "

本次是微信群聊：参与者较多，请区分发言人并归纳讨论脉络。"
        }
        "official" | "service" => {
            "

本次是公众号/服务号推送：以文章和通知为主，请提炼要点与可执行信息。"
        }
        _ => {
            "

本次是一对一私聊：只有两位参与者，请按话题与时间整理，不要写成群会议纪要。"
        }
    }
}

/// 提炼请求头：会话名、类型、条数与时间范围。
pub fn prompt_header(
    name: &str,
    kind: &str,
    count: usize,
    from: Option<i64>,
    to: Option<i64>,
) -> String {
    let mut head = format!(
        "会话名：{name}
会话类型：{}
消息条数：{count}",
        kind_label(kind)
    );
    if from.is_some() || to.is_some() {
        let fmt = |t: Option<i64>| {
            t.and_then(|x| chrono::DateTime::from_timestamp(x, 0))
                .map(|d| {
                    d.with_timezone(&chrono::Local)
                        .format("%Y-%m-%d %H:%M")
                        .to_string()
                })
                .unwrap_or_else(|| "不限".into())
        };
        head.push_str(&format!(
            "
时间范围：{} ~ {}",
            fmt(from),
            fmt(to)
        ));
    }
    head
}

pub fn trunc_chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// 单行摘要：去换行 + 截断
fn snip(s: &str, n: usize) -> String {
    s.replace(['\n', '\r'], " ").chars().take(n).collect()
}

/// 提炼前的内容清单（前端勾选）
#[derive(serde::Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ContextItem {
    pub key: String,
    /// 图片 / 视频 / 文件 / 链接
    pub kind: String,
    /// 展示用：文件名或消息摘要
    pub label: String,
    /// 展示用：能否提取内容
    pub detail: String,
    pub can_parse: bool,
    /// 图片/视频的消息 local_id（前端拉缩略图用）
    pub local_id: Option<i64>,
    /// 视频 md5（拉封面图用）
    pub md5: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub media_length: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_ts: Option<i64>,
}

fn sender_display(m: &db::Msg) -> String {
    let s = m.sender.trim();
    if s.is_empty() || s == "null" || s == "None" {
        "未知".into()
    } else {
        s.to_string()
    }
}

fn ext_parsable(name: &str) -> bool {
    let ext = name.rsplit('.').next().unwrap_or("").to_lowercase();
    crate::preview::supported(&ext)
}

/// 扫描本次提炼的非文字内容（图片/视频/文件/链接），供前端勾选
pub fn scan_items(msgs: &[db::Msg]) -> Vec<ContextItem> {
    let mut out = Vec::new();
    const MAX_IMAGES: usize = 12;
    const MAX_FILES: usize = 10;
    const MAX_LINKS: usize = 6;

    let imgs: Vec<&db::Msg> = msgs
        .iter()
        .filter(|m| m.kind == "图片")
        .take(MAX_IMAGES)
        .collect();
    for (i, m) in imgs.iter().enumerate() {
        out.push(ContextItem {
            key: format!("images:{i}"),
            kind: "图片".into(),
            label: format!("图片 [{}] {}", m.time, sender_display(m)),
            detail: m.body.chars().take(60).collect(),
            can_parse: true,
            local_id: Some(m.local_id),
            md5: None,
            media_length: None,
            file_ts: None,
        });
    }
    // 视频（抽封面帧/本体帧）单独列，key 与 gather_context 的 videos:{i} 对应
    let vids: Vec<&db::Msg> = msgs.iter().filter(|m| m.kind == "视频").take(4).collect();
    for (i, m) in vids.iter().enumerate() {
        out.push(ContextItem {
            key: format!("videos:{i}"),
            kind: "视频".into(),
            label: format!("视频 [{}] {}", m.time, sender_display(m)),
            detail: m.body.chars().take(60).collect(),
            can_parse: true,
            local_id: Some(m.local_id),
            md5: video_md5(&m.body).map(str::to_owned),
            media_length: m.media_length,
            file_ts: None,
        });
    }
    let files: Vec<&db::Msg> = msgs
        .iter()
        .filter(|m| m.file_name.is_some())
        .take(MAX_FILES)
        .collect();
    for (i, m) in files.iter().enumerate() {
        let name = m.file_name.clone().unwrap_or_default();
        let ok = ext_parsable(&name);
        out.push(ContextItem {
            key: format!("files:{i}"),
            kind: "文件".into(),
            label: name.clone(),
            detail: if ok {
                "支持解析内容".into()
            } else {
                "仅文件名（未勾选可保留）".into()
            },
            can_parse: ok,
            local_id: Some(m.local_id),
            md5: None,
            media_length: m.media_length,
            file_ts: Some(m.ts),
        });
    }
    let links: Vec<&db::Msg> = msgs
        .iter()
        .filter(|m| m.url.is_some())
        .take(MAX_LINKS)
        .collect();
    for (i, m) in links.iter().enumerate() {
        let url = m.url.clone().unwrap_or_default();
        out.push(ContextItem {
            key: format!("links:{i}"),
            kind: "链接".into(),
            label: url.clone(),
            detail: "抓取正文（需要时）".into(),
            can_parse: true,
            local_id: None,
            md5: None,
            media_length: None,
            file_ts: None,
        });
    }
    out
}

/// 采集上下文（按 included 选择解析哪些内容；None = 全部）
/// 采集上下文：返回 (图片 bytes+mime, 图片说明, 文件正文, 链接正文)

pub(crate) fn video_md5(body: &str) -> Option<&str> {
    let value = body.split_once("md5=")?.1.trim().get(..32)?;
    value
        .bytes()
        .all(|c| c.is_ascii_hexdigit())
        .then_some(value)
}

pub fn gather_context(
    app: &AppHandle,
    dbp: &Path,
    dec: &Path,
    gid: &str,
    msgs: &[db::Msg],
    included: Option<&std::collections::HashSet<String>>,
    cookies: Option<&std::collections::HashMap<String, String>>,
) -> (
    Vec<(Vec<u8>, String)>,
    Vec<String>,
    Vec<String>,
    Vec<String>,
) {
    let selected = |k: &str| included.map(|s| s.contains(k)).unwrap_or(true);
    let mut images: Vec<(Vec<u8>, String)> = Vec::new();
    let mut image_notes: Vec<String> = Vec::new();
    let mut file_texts: Vec<String> = Vec::new();
    let mut link_texts: Vec<String> = Vec::new();

    const MAX_IMAGES: usize = 12;
    const MAX_FILES: usize = 10;
    const MAX_LINKS: usize = 6;
    const MAX_LINK_CHARS: usize = 3500;

    // ---- 图片 ----
    let img_msgs: Vec<&db::Msg> = msgs
        .iter()
        .filter(|m| m.kind == "图片")
        .take(MAX_IMAGES)
        .collect();
    let total_img = img_msgs.len();
    for (i, m) in img_msgs.iter().enumerate() {
        if cancelled() {
            break;
        }
        if !selected(&format!("images:{i}")) {
            image_notes.push(format!(
                "- [{}] {}：{}（未勾选，未分析画面，仅保留说明）",
                m.time,
                m.sender,
                snip(&m.body, 40)
            ));
            continue;
        }
        let _ = app.emit(
            "refine-progress",
            serde_json::json!({
                "phase":"images","done":i,"total":total_img,
                "key": format!("images:{i}"), "status":"pending",
                "text": format!("图片 {}/{} · [{}] {}：{}", i + 1, total_img, m.time, m.sender, snip(&m.body, 26))
            }),
        );
        match media::image_bytes_for_msg(dbp, dec, gid, m.local_id) {
            Some((bytes, mime)) => {
                image_notes.push(format!(
                    "- [{}] {}：{}（{} 字节，已随附）",
                    m.time,
                    m.sender,
                    m.body,
                    bytes.len()
                ));
                images.push((bytes, mime));
                let _ = app.emit(
                    "refine-progress",
                    serde_json::json!({
                        "phase":"images","done":i + 1,"total":total_img,
                        "key": format!("images:{i}"), "status":"ok",
                        "text": format!("图片 {}/{} · [{}] {}：已读取原图", i + 1, total_img, m.time, m.sender)
                    }),
                );
            }
            None => {
                image_notes.push(format!(
                    "- [{}] {}：{}（本地无原图，无法分析画面）",
                    m.time, m.sender, m.body
                ));
                let _ = app.emit(
                    "refine-progress",
                    serde_json::json!({
                        "phase":"images","done":i + 1,"total":total_img,
                        "key": format!("images:{i}"), "status":"fail",
                        "text": format!("图片 {}/{} · [{}] {}：本地无原图，仅保留说明", i + 1, total_img, m.time, m.sender)
                    }),
                );
            }
        }
    }

    // ---- 视频：抽封面帧 ----
    let vid_msgs: Vec<&db::Msg> = msgs.iter().filter(|m| m.kind == "视频").take(4).collect();
    let total_v = vid_msgs.len();
    for (i, m) in vid_msgs.iter().enumerate() {
        if cancelled() {
            break;
        }
        if !selected(&format!("videos:{i}")) {
            image_notes.push(format!(
                "- [{}] {}：{}（视频未勾选，未抽帧，仅保留说明）",
                m.time,
                m.sender,
                snip(&m.body, 40)
            ));
            continue;
        }
        let _ = app.emit(
            "refine-progress",
            serde_json::json!({
                "phase":"images","done":i,"total":total_v,
                "key": format!("videos:{i}"), "status":"pending",
                "text": format!("视频 {}/{} · [{}] {}：正在抽取封面帧…", i + 1, total_v, m.time, m.sender)
            }),
        );
        let md5v = video_md5(&m.body);
        let mut done = false;
        let mut via = "";
        // 1) 视频本体在本地 → 抽帧（最准）
        if let Some(mp4) =
            media::local_video(dbp, Some((dec, gid, m.local_id)), md5v, m.media_length)
        {
            if let Some(frame) = media::extract_video_frame(&mp4) {
                images.push((frame, "image/jpeg".into()));
                done = true;
                via = "封面帧随附";
            }
        }
        // 2) 本体没有但微信存了封面图 → 直接用封面（AI 仍能看到画面）
        if !done {
            if let Some(jpg) = media::video_cover(dbp, dec, gid, m.local_id, md5v) {
                images.push((jpg, "image/jpeg".into()));
                done = true;
                via = "视频本体未下载，改用微信缓存封面图";
            }
        }
        if done {
            image_notes.push(format!(
                "- [{}] {}：{}（{}）",
                m.time, m.sender, m.body, via
            ));
        } else {
            image_notes.push(format!(
                "- [{}] {}：{}（视频本体与封面均不在本地，仅能使用元信息：时长/大小）",
                m.time, m.sender, m.body
            ));
        }
        let _ = app.emit(
            "refine-progress",
            serde_json::json!({
                "phase":"images","done":i + 1,"total":total_v,
                "key": format!("videos:{i}"), "status": if done {"ok"} else {"fail"},
                "text": if done {
                    format!("视频 {}/{} · [{}] {}：已抽封面帧", i + 1, total_v, m.time, m.sender)
                } else {
                    format!("视频 {}/{} · [{}] {}：本地无视频文件，仅元信息", i + 1, total_v, m.time, m.sender)
                }
            }),
        );
    }

    // ---- 文件正文 ----
    let file_msgs: Vec<&db::Msg> = msgs
        .iter()
        .filter(|m| m.file_name.is_some())
        .take(MAX_FILES)
        .collect();
    let total_f = file_msgs.len();
    for (i, m) in file_msgs.iter().enumerate() {
        if cancelled() {
            break;
        }
        if !selected(&format!("files:{i}")) {
            let keep = m.file_name.clone().unwrap_or_default();
            file_texts.push(format!("### 文件：{keep}（未勾选，仅保留文件名）"));
            let _ = app.emit(
                "refine-progress",
                serde_json::json!({
                    "phase":"files","done":i,"total":total_f,
                    "key": format!("files:{i}"), "status":"ok",
                    "text": format!("文件 {}/{} · {}：未勾选，仅保留文件名", i + 1, total_f, keep)
                }),
            );
            continue;
        }
        let fname = m.file_name.clone().unwrap_or_default();
        let _ = app.emit(
            "refine-progress",
            serde_json::json!({
                "phase":"files","done":i,"total":total_f,
                "key": format!("files:{i}"), "status":"pending",
                "text": format!("文件 {}/{} · {}：正在解析正文…", i + 1, total_f, fname)
            }),
        );
        let (status, detail) = match media::find_attachment(dbp, &fname, m.media_length, Some(m.ts))
        {
            Some(p) => {
                let content = media::preview_any_file(&p);
                match content {
                    Some(t) => {
                        let chars = t.chars().count();
                        file_texts.push(format!(
                            "### 文件：{}\n{}",
                            fname,
                            trunc_chars(&t, MAX_FILE_CHARS)
                        ));
                        ("ok", format!("已提取正文 {} 字", chars.min(MAX_FILE_CHARS)))
                    }
                    None => {
                        let bytes = std::fs::metadata(&p).map(|x| x.len()).unwrap_or(0);
                        file_texts.push(format!(
                            "### 文件：{} — 二进制/不支持解析（{} 字节）",
                            fname, bytes
                        ));
                        ("fail", format!("二进制/不支持解析（{} 字节）", bytes))
                    }
                }
            }
            None => {
                file_texts.push(format!("### 文件：{} — 本地不存在", fname));
                ("fail", "本地不存在".to_string())
            }
        };
        let _ = app.emit(
            "refine-progress",
            serde_json::json!({
                "phase":"files","done":i + 1,"total":total_f,
                "key": format!("files:{i}"), "status": status,
                "text": format!("文件 {}/{} · {}：{}", i + 1, total_f, fname, detail)
            }),
        );
    }

    // ---- 链接正文 ----
    let link_msgs: Vec<&db::Msg> = msgs
        .iter()
        .filter(|m| m.url.is_some())
        .take(MAX_LINKS)
        .collect();
    let total_l = link_msgs.len();
    for (i, m) in link_msgs.iter().enumerate() {
        if cancelled() {
            break;
        }
        if !selected(&format!("links:{i}")) {
            let url = m.url.clone().unwrap_or_default();
            link_texts.push(format!("### 链接：{url}（未勾选，仅保留链接）"));
            continue;
        }

        let url = m.url.clone().unwrap_or_default();
        let _ = app.emit(
            "refine-progress",
            serde_json::json!({
                "phase":"links","done":i,"total":total_l,
                "key": format!("links:{i}"), "status":"pending",
                "text": format!("链接 {}/{} · 正在抓取：{}", i + 1, total_l, snip(&url, 56))
            }),
        );
        let ck = cookies.and_then(|m| m.get(&url)).map(|s| s.as_str());
        let ok = match media::fetch_link_text_with(&url, MAX_LINK_CHARS, ck) {
            Some(t) => {
                let chars = t.chars().count();
                link_texts.push(format!(
                    "### 链接（{} {}）：{}\n{}",
                    m.time, m.sender, url, t
                ));
                Some(chars)
            }
            None => {
                link_texts.push(format!(
                    "### 链接（{} {}）：{} — 抓取失败（需登录或反爬，仅保留链接元信息）",
                    m.time, m.sender, url
                ));
                None
            }
        };
        let _ = app.emit(
            "refine-progress",
            serde_json::json!({
                "phase":"links","done":i + 1,"total":total_l,
                "key": format!("links:{i}"), "status": if ok.is_some() {"ok"} else {"fail"},
                "text": match ok {
                    Some(c) => format!("链接 {}/{} · 已抓取正文 {} 字：{}", i + 1, total_l, c, snip(&url, 40)),
                    None => format!("链接 {}/{} · 抓取失败（需登录或反爬，仅保留链接元信息）：{}", i + 1, total_l, snip(&url, 40)),
                }
            }),
        );
    }

    (images, image_notes, file_texts, link_texts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_header_and_hint_follow_session_kind() {
        let head = prompt_header("老婆", "private", 71, None, None);
        assert!(head.contains("会话名：老婆"));
        assert!(head.contains("会话类型：私聊"));
        assert!(head.contains("消息条数：71"));
        assert!(!head.contains("群"));
        assert!(kind_hint("private").contains("一对一私聊"));
        assert!(kind_hint("group").contains("微信群聊"));
        assert_eq!(kind_label("official"), "公众号");
        assert!(prompt_header("群", "group", 2, Some(0), Some(0)).contains("会话类型：群聊"));
    }
}
