// 数据库查询：会话列表 / 消息提取（完整格式解析）
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Result};
use md5::{Digest, Md5};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Group {
    pub id: String,
    pub name: String,
    pub last_time: i64,
    pub msg_count: i64,
}

/// 会话 ID → 类型。列表和提炼共用，避免把私聊错当群聊。
pub fn session_kind(id: &str) -> &'static str {
    if id.ends_with("@chatroom") {
        "group"
    } else if id.starts_with("gh_") {
        "official"
    } else if id.ends_with("@openim") {
        "openim"
    } else if id.starts_with("wxid_") || !id.contains('@') {
        "private"
    } else {
        "other"
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub last_msg: String,
    pub last_time: i64,
    pub unread: i64,
    pub msg_count: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Msg {
    pub local_id: i64,
    pub time: String,
    pub ts: i64,
    pub sender: String,
    pub kind: String,
    pub body: String,
    /// 文件消息的文件名（用于本地文件查找/预览）
    pub file_name: Option<String>,
    /// 可点击链接（链接卡片/文本内 URL）
    pub url: Option<String>,
    /// 原始 local_type（用于排查未识别类型）
    pub raw_type: i64,
    /// 是否成功解析（false = 未识别类型）
    pub parsed: bool,
    /// 收藏/商店表情的 md5（local_type=47 且 type=1|2）
    pub sticker_md5: Option<String>,
    /// 表情 CDN 直链（微信 CDN，长期有效，可直接 GET 到原图/缩略图）
    pub sticker_cdn: Option<String>,
    /// 图片/视频本体大小（从原始 XML 的 length 属性解析）。
    /// `body` 是 simplify 之后的文本、已丢失该字段，所以单独存一份。
    pub media_length: Option<u64>,
}

fn open(p: &Path) -> Result<rusqlite::Connection> {
    rusqlite::Connection::open(p).map_err(|e| anyhow!("打开 {} 失败: {e}", p.display()))
}

/// 枚举 `message/` 下所有聊天消息分库：
/// - `message_<N>.db`：私聊 / 群聊
/// - `biz_message_<N>.db`：公众号，表结构与 message_ 完全相同（都有 Name2Id + Msg_ 表）
///
/// 微信按会话分表，同一会话的 `Msg_<md5>` 表只落在其中一个分库；
/// 读会话和统计条数必须遍历全部，否则公众号会话会显示为空。
/// `message_fts.db` / `message_resource.db` / `media_0.db` 是索引与媒体元数据，不在其列。
pub fn message_dbs(dec_dir: &Path) -> Vec<PathBuf> {
    let dir = dec_dir.join("message");
    let mut out: Vec<(u8, u32, PathBuf)> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            // kind 0 = 普通消息库，1 = 公众号消息库；先读普通库，公众号跟随
            for (prefix, kind) in [("message_", 0u8), ("biz_message_", 1u8)] {
                let Some(idx) = name
                    .strip_prefix(prefix)
                    .and_then(|r| r.strip_suffix(".db"))
                    .and_then(|n| n.parse::<u32>().ok())
                else {
                    continue;
                };
                out.push((kind, idx, e.path()));
                break;
            }
        }
    }
    out.sort_by_key(|(k, i, _)| (*k, *i));
    if out.is_empty() {
        // 兜底：目录还没就绪时保持旧行为，让上层报「打不开」而不是静默返回空
        return vec![dir.join("message_0.db")];
    }
    out.into_iter().map(|(_, _, p)| p).collect()
}

// ---------------- 会话 ----------------

pub fn list_sessions(dec_dir: &Path) -> Result<Vec<Session>> {
    let session_p = dec_dir.join("session").join("session.db");
    let contact_p = dec_dir.join("contact").join("contact.db");
    let sc = open(&session_p)?;
    let cc = open(&contact_p)?;
    // 消息可能分散在 message_0 / message_1 … 每个会话的表只在一个分库里，
    // 计数必须遍历全部分库。
    let mcs: Vec<rusqlite::Connection> = message_dbs(dec_dir)
        .iter()
        .filter_map(|p| open(p).ok())
        .collect();
    if mcs.is_empty() {
        return Err(anyhow!("未找到消息库（message/message_*.db）"));
    }

    let mut names: HashMap<String, String> = HashMap::new();
    let mut st = cc.prepare("SELECT username, nick_name, remark FROM contact")?;
    let rows = st.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, Option<String>>(1)?,
            r.get::<_, Option<String>>(2)?,
        ))
    })?;
    for row in rows {
        let (u, n, rmk) = row?;
        let name = rmk
            .filter(|s| !s.is_empty())
            .or(n)
            .unwrap_or_else(|| u.clone());
        names.insert(u, name);
    }

    let mut out = Vec::new();
    let mut st =
        sc.prepare("SELECT username, unread_count, summary, last_timestamp FROM SessionTable")?;
    let rows = st.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, Option<i64>>(1)?,
            r.get::<_, Option<String>>(2)?,
            r.get::<_, Option<i64>>(3)?,
        ))
    })?;
    for row in rows {
        let (id, unread, summary, ts) = row?;
        let tab = format!("Msg_{:x}", Md5::digest(id.as_bytes()));
        let mut cnt: i64 = 0;
        for mc in &mcs {
            cnt += mc
                .query_row(&format!("SELECT COUNT(*) FROM \"{tab}\""), [], |r| r.get(0))
                .unwrap_or(0);
        }
        if id.contains("placeholder")
            || id == "brandservicesessionholder"
            || id == "brandsessionholder"
        {
            continue;
        }
        let kind = session_kind(&id);
        let name = names.get(&id).cloned().unwrap_or_else(|| id.clone());
        out.push(Session {
            id,
            name,
            kind: kind.to_string(),
            last_msg: summary.unwrap_or_default(),
            last_time: ts.unwrap_or(0),
            unread: 0, // 只读客户端无法同步已读状态，不显示未读
            msg_count: cnt,
        });
    }
    out.sort_by(|a, b| b.last_time.cmp(&a.last_time));
    Ok(out)
}

// 兼容旧接口
pub fn list_groups(dec_dir: &Path) -> Result<Vec<Group>> {
    let sessions = list_sessions(dec_dir)?;
    Ok(sessions
        .into_iter()
        .filter(|s| s.kind == "group")
        .map(|s| Group {
            id: s.id,
            name: s.name,
            last_time: s.last_time,
            msg_count: s.msg_count,
        })
        .collect())
}

// ---------------- 文本处理 ----------------

/// 对外暴露：解压一条消息的原始正文（缺失媒体扫描需要在总览里取 XML length）
pub fn message_text_of(content: Option<&[u8]>) -> String {
    let Some(b) = content else {
        return String::new();
    };
    if let Some(t) = zstd_decompress(b) {
        return t;
    }
    String::from_utf8_lossy(b).to_string()
}

fn zstd_decompress(b: &[u8]) -> Option<String> {
    if b.len() < 4 || b[..4] != [0x28, 0xb5, 0x2f, 0xfd] {
        return None;
    }
    // 优先 decode_all（快），失败再走 stream_reader（兼容未知内容大小的帧）
    if let Ok(v) = zstd::stream::decode_all(b) {
        return Some(String::from_utf8_lossy(&v).to_string());
    }
    let mut cursor = std::io::Cursor::new(b);
    let mut out = Vec::new();
    match zstd::stream::copy_decode(&mut cursor, &mut out) {
        Ok(_) if !out.is_empty() => Some(String::from_utf8_lossy(&out).to_string()),
        _ => None,
    }
}

fn strip_prefix(t: &str) -> &str {
    if let Some(i) = t.find(":\n") {
        if i < 80 {
            return &t[i + 2..];
        }
    }
    t
}

fn xml_field(xml: &str, tag: &str) -> String {
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let mut from = 0usize;
    while let Some(rel) = xml[from..].find(&open) {
        let s = from + rel;
        let after = &xml[s + open.len()..];
        let ok_boundary = matches!(
            after.chars().next(),
            Some('>') | Some(' ') | Some('\t') | Some('\n') | Some('\r') | Some('/')
        );
        if ok_boundary {
            if let Some(gt) = xml[s..].find('>') {
                // 自闭合标签（<content />、<url />）没有值：直接跳过。
                // 否则会把后面同名标签的闭合当成它的结尾，把整段 XML 吞进来。
                if xml[s..s + gt].trim_end().ends_with('/') {
                    from = s + open.len();
                    continue;
                }
                let start_b = s + gt + 1;
                if let Some(e) = xml[start_b..].find(&close) {
                    let mut v = xml[start_b..start_b + e].to_string();
                    v = v.replace("<![CDATA[", "").replace("]]>", "");
                    return v.trim().to_string();
                }
            }
        }
        from = s + open.len();
    }
    String::new()
}

fn html_unescape(s: &str) -> String {
    let s = s
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&amp;", "&");
    // 数字字符引用：recordinfo 的 desc 里常见 &#x20; / &#x0A;
    let mut out = String::with_capacity(s.len());
    let mut rest = s.as_str();
    while let Some(pos) = rest.find("&#") {
        out.push_str(&rest[..pos]);
        let after = &rest[pos + 2..];
        let code = after.find(';').filter(|&e| e <= 8).and_then(|e| {
            let token = &after[..e];
            let n = if let Some(h) = token.strip_prefix('x').or_else(|| token.strip_prefix('X')) {
                u32::from_str_radix(h, 16).ok()
            } else {
                token.parse::<u32>().ok()
            };
            n.and_then(char::from_u32).map(|c| (c, e))
        });
        if let Some((c, e)) = code {
            out.push(c);
            rest = &after[e + 1..];
        } else {
            out.push_str("&#");
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

fn xml_attr(xml: &str, tag: &str, attr: &str) -> String {
    let open = format!("<{tag}");
    let mut from = 0usize;
    while let Some(rel) = xml[from..].find(&open) {
        let s = from + rel;
        let rest = &xml[s..];
        let head_end = rest.find('>').unwrap_or(rest.len());
        let head = &rest[..head_end];
        // 微信 XML 属性写法不统一：`md5="…"` 与 `cdnurl = "…"` 都有，
        // 所以先定位 " attr"，再跳过 = 两侧的任意空白。
        let needle = format!(" {attr}");
        let mut idx = 0usize;
        while let Some(rel2) = head[idx..].find(&needle) {
            let a = idx + rel2;
            let after = head[a + needle.len()..].trim_start();
            if let Some(v) = after.strip_prefix('=') {
                let v = v.trim_start();
                let q = v.chars().next().unwrap_or('"');
                if q == '"' || q == '\'' {
                    if let Some(e) = v[1..].find(q) {
                        return v[1..1 + e].to_string();
                    }
                }
            }
            idx = a + needle.len();
        }
        from = s + open.len();
    }
    String::new()
}

fn link_value(xml: &str, name: &str) -> String {
    let needle = format!("<link name=\"{name}\"");
    if let Some(i) = xml.find(&needle) {
        let rest = &xml[i..];
        let end = rest.find("</link>").unwrap_or(rest.len());
        let seg = &rest[..end];
        // nickname 优先（微信界面显示昵称）；其次是 username；
        // link_plain 类型（如 $others$ 参与人列表）只有 <plain>
        for tag in ["nickname", "username", "plain"] {
            let open = format!("<{tag}>");
            if let Some(u) = seg.find(&open) {
                let v = &seg[u + open.len()..];
                let close = format!("</{tag}>");
                if let Some(e) = v.find(&close) {
                    let s = v[..e]
                        .replace("<![CDATA[", "")
                        .replace("]]>", "")
                        .trim()
                        .to_string();
                    if !s.is_empty() {
                        return s;
                    }
                    break;
                }
            }
        }
    }
    String::new()
}

/// 按字符安全截断（不会切坏 UTF-8）
fn trunc_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

fn human_size(n: u64) -> String {
    if n >= 1024 * 1024 {
        format!("{:.1}MB", n as f64 / 1048576.0)
    } else if n >= 1024 {
        format!("{:.0}KB", n as f64 / 1024.0)
    } else {
        format!("{n}B")
    }
}

/// 全部消息格式 → 可读文本
fn simplify(t: &str) -> String {
    let t = t.trim();
    if t.is_empty() {
        return "[空消息]".to_string();
    }
    if !t.starts_with('<') {
        let s = t.replace("[]", "[表情]");
        return if s.trim().is_empty() {
            "[消息]".into()
        } else {
            s
        };
    }
    if t.starts_with("<a ") {
        let title = xml_attr(t, "a", "title");
        return if title.is_empty() {
            "[链接]".into()
        } else {
            format!("[链接] {title}")
        };
    }
    // 表情（emoji 消息）
    if t.contains("<emoji ") || t.contains("<emoji>") {
        let md5 = xml_attr(t, "emoji", "md5");
        let name = xml_attr(t, "emoji", "desc");
        let cdn = xml_attr(t, "emoji", "cdnurl");
        let mut p = vec!["[表情]".to_string()];
        if !name.is_empty() {
            p.push(name);
        }
        if !md5.is_empty() {
            p.push(format!("md5={md5}"));
        }
        if p.len() == 1 && !cdn.is_empty() {
            p.push("(网络表情)".to_string());
        }
        return p.join(" ");
    }
    if t.contains("<img ") {
        let md5 = xml_attr(t, "img", "md5");
        let len: u64 = xml_attr(t, "img", "length").parse().unwrap_or(0);
        let w = xml_attr(t, "img", "cdnthumbwidth");
        let h = xml_attr(t, "img", "cdnthumbheight");
        let mut p = vec!["[图片]".to_string()];
        if !w.is_empty() && !h.is_empty() && w != "0" && h != "0" {
            p.push(format!("{w}x{h}"));
        }
        if len > 0 {
            p.push(human_size(len));
        }
        if !md5.is_empty() {
            p.push(format!("md5={md5}"));
        }
        return p.join(" ");
    }
    if t.contains("<videomsg ") || t.contains("<video ") {
        let len: u64 = xml_attr(t, "videomsg", "playlength").parse().unwrap_or(0);
        let md5 = xml_attr(t, "videomsg", "md5");
        let mut p = vec!["[视频]".to_string()];
        if len > 0 {
            p.push(format!("{len}秒"));
        }
        if !md5.is_empty() {
            p.push(format!("md5={md5}"));
        }
        return p.join(" ");
    }
    if t.contains("<voicemsg ") {
        let len: u64 = xml_attr(t, "voicemsg", "voicelength").parse().unwrap_or(0);
        let mut p = vec!["[语音]".to_string()];
        if len > 0 {
            p.push(format!("{len}毫秒"));
        }
        return p.join(" ");
    }
    if t.contains("<location ") {
        let label = xml_attr(t, "location", "label");
        let poi = xml_attr(t, "location", "poiname");
        let phone = xml_attr(t, "location", "poiPhone");
        let mut p = vec!["[位置]".to_string()];
        if !poi.is_empty() {
            p.push(poi);
        }
        if !label.is_empty() {
            p.push(label);
        }
        if !phone.is_empty() {
            p.push(phone);
        }
        return p.join(" · ");
    }
    if t.contains("<msg bigheadimgurl") || t.contains("<msg smallheadimgurl") {
        let nick = xml_attr(t, "msg", "nickname");
        let user = xml_attr(t, "msg", "username");
        return format!("[名片] {nick} ({user})");
    }
    if t.contains("<sysmsg") {
        let tmpl = xml_field(t, "template");
        let mut s = if tmpl.is_empty() {
            xml_field(t, "plain")
        } else {
            tmpl
        };
        for name in [
            "username",
            "adder",
            "from",
            "names",
            "inviter",
            "wcusername",
        ] {
            let v = link_value(t, name);
            if !v.is_empty() {
                s = s.replace(&format!("${name}$"), &v);
            }
        }
        if s.is_empty() {
            s = "[系统消息]".to_string();
        }
        // 系统消息在微信里是居中的浅色提示，自身已足够表意，不再加 [系统] 前缀
        return s;
    }
    if t.contains("<weappinfo") {
        let title = xml_field(t, "title");
        let source = xml_attr(t, "weappinfo", "appname");
        return format!("[小程序] {title} {source}").trim().to_string();
    }
    if t.contains("<refermsg>") {
        // 必须在 refermsg 块内取 content：外层 appmsg 可能先有一个空
        // <content />（引用卡片时），跨块提取会吞掉整段字段 XML。
        let block = xml_field(t, "refermsg");
        let src = if block.is_empty() { t } else { block.as_str() };
        let refer_raw = xml_field(src, "content");
        let displayname = xml_field(src, "displayname");
        let rtype = xml_field(src, "type");
        let reply = xml_field(t, "title");
        let refer_plain = html_unescape(&refer_raw);
        let refer_text = refer_plain.trim();
        // content 可能是 "发送者: <?xml...>"（引用图片/文件时），先剥前缀再按 XML 解析
        let xml_part = refer_text.find('<').map(|i| &refer_text[i..]).filter(|x| {
            x.starts_with("<?xml")
                || x.starts_with("<msg")
                || x.starts_with("<appmsg")
                || x.starts_with("<img")
                || x.starts_with("<videomsg")
                || x.starts_with("<voicemsg")
                || x.starts_with("<emoji")
                || x.starts_with("<location")
        });
        let refer = if let Some(xml_part) = xml_part {
            // 被引用的是卡片/图片/视频等 XML 消息
            let t2 = xml_field(xml_part, "title");
            let d2 = xml_field(xml_part, "des");
            if !t2.is_empty() {
                let mut s = t2;
                if !d2.is_empty() {
                    s.push_str(" - ");
                    s.push_str(&trunc_chars(&d2.replace('\n', " "), 80));
                }
                s
            } else if xml_part.contains("<img") {
                "[图片]".to_string()
            } else if xml_part.contains("<videomsg") {
                "[视频]".to_string()
            } else if xml_part.contains("<voicemsg") {
                "[语音]".to_string()
            } else {
                "[卡片]".to_string()
            }
        } else {
            refer_text.replace('\n', " ").trim().to_string()
        };
        // content 为空（引用图片/表情等）时按引用类型给占位
        let refer = if refer.is_empty() {
            match rtype.trim() {
                "3" => "[图片]".to_string(),
                "34" => "[语音]".to_string(),
                "43" => "[视频]".to_string(),
                "47" => "[表情]".to_string(),
                "49" => "[卡片]".to_string(),
                _ if !displayname.is_empty() => format!("{displayname} 的消息"),
                _ => "[消息]".to_string(),
            }
        } else {
            refer
        };
        // 结构：[引用] @发送者\x1f引用内容\x1f回复内容
        // \x1f 作为分隔符，前端据此渲染微信式引用卡片
        let mut s = format!("[引用] @{}", displayname);
        s.push('\u{1f}');
        s.push_str(&refer);
        s.push('\u{1f}');
        if !reply.is_empty() {
            s.push_str(&reply);
        }
        return s;
    }
    if t.contains("<appmsg") {
        let ty = xml_field(t, "type");
        let title = xml_field(t, "title");
        let des = xml_field(t, "des");
        let url = xml_field(t, "url");
        let total: u64 = xml_field(t, "totallen").parse().unwrap_or(0);
        return match ty.as_str() {
            "6" => {
                let title =
                    quick_xml::escape::unescape(&title).unwrap_or_else(|_| title.as_str().into());
                let mut s = format!("[文件] {title}");
                if total > 0 {
                    s.push_str(&format!(" ({})", human_size(total)));
                }
                s
            }
            "5" => {
                let mut s = format!("[链接] {title}");
                if !des.is_empty() {
                    s.push_str(&format!(" - {}", &trunc_chars(&des, 120)));
                }
                if !url.is_empty() {
                    s.push_str(&format!(" {url}"));
                }
                s
            }
            "19" => {
                // 聊天记录：des 每行一条（发送者: 内容）；缺失时回退 recorditem 的 desc。
                let mut lines: Vec<String> = des
                    .lines()
                    .map(|l| l.trim().to_string())
                    .filter(|l| !l.is_empty())
                    .collect();
                let ri = xml_field(t, "recorditem");
                let rec_src = if ri.is_empty() { t } else { ri.as_str() };
                let declared: usize = xml_attr(rec_src, "datalist", "count").parse().unwrap_or(0);
                if lines.is_empty() {
                    let d = html_unescape(&xml_field(rec_src, "desc"));
                    lines = d
                        .lines()
                        .map(|l| l.trim().to_string())
                        .filter(|l| !l.is_empty())
                        .collect();
                }
                let count = if declared > 0 { declared } else { lines.len() };
                let ttl = if title.is_empty() {
                    "聊天记录"
                } else {
                    title.as_str()
                };
                let mut s = format!("[聊天记录] {ttl}（{count} 条）");
                for (i, line) in lines.iter().take(30).enumerate() {
                    s.push_str(&format!("\n{}. {line}", i + 1));
                }
                if lines.len() > 30 {
                    s.push_str(&format!("\n…还有 {} 条", lines.len() - 30));
                }
                s
            }
            "8" => {
                let md5 = xml_field(t, "emoticonmd5");
                let mut s = "[表情]".to_string();
                if !title.is_empty() {
                    s.push(' ');
                    s.push_str(&title);
                }
                if !md5.is_empty() {
                    s.push_str(&format!(" md5={md5}"));
                }
                s
            }
            "3" => format!("[音乐] {title}"),
            "4" => format!("[视频链接] {title}"),
            "33" | "36" => format!("[小程序] {title}"),
            "51" => format!("[视频号] {title}"),
            "57" => format!("[引用] {title}"),
            "2000" | "2001" => format!("[红包/转账] {title}"),
            "62" => format!("[视频号] {title}"),
            _ => {
                let mut s = format!("[卡片] {title}");
                if !des.is_empty() {
                    s.push_str(&format!(" - {}", &trunc_chars(&des, 120)));
                }
                s
            }
        };
    }
    // 兜底：抽所有非空标签文本
    let mut parts = Vec::new();
    let mut rest = t;
    while let Some(a) = rest.find('>') {
        let after = &rest[a + 1..];
        if let Some(b) = after.find('<') {
            let txt = after[..b].trim();
            if txt.len() > 1 {
                parts.push(txt.to_string());
            }
            rest = &after[b..];
        } else {
            break;
        }
    }
    if parts.is_empty() {
        // 无文本节点：尝试抽属性值做线索
        let mut attrs = Vec::new();
        for line in t.lines() {
            let l = line.trim();
            if l.starts_with('<') && l.contains('=') {
                if let Some(eq) = l.find('=') {
                    let key = l[1..eq].trim().to_string();
                    let val = l[eq + 1..].trim_matches(|c| {
                        c == '>' || c == '"' || c == '\'' || c == '/' || c == ' '
                    });
                    if !val.is_empty() && val.len() > 1 && key.len() < 24 {
                        attrs.push(format!("{key}={}", trunc_chars(val, 40)));
                    }
                }
            }
            if attrs.len() >= 6 {
                break;
            }
        }
        if attrs.is_empty() {
            format!("[卡片] 未解析出内容（原始 {} 字节）", t.len())
        } else {
            format!("[卡片] {}", attrs.join(" / "))
        }
    } else {
        format!("[卡片] {}", trunc_chars(&parts.join(" / "), 300))
    }
}

// ---------------- 消息 ----------------

/// 解析 chat_room.ext_buffer（protobuf）中的群成员：
/// repeated Member { 1: wxid, 2: 群昵称(display_name), 3: 类型, 4: 邀请人wxid }
/// 只收集设置了群昵称的成员；微信群里显示的就是这个名字。
fn parse_chat_room_members(buf: &[u8], out: &mut HashMap<String, String>) {
    fn varint(b: &[u8], i: &mut usize) -> u64 {
        let mut v = 0u64;
        let mut s = 0u32;
        while *i < b.len() {
            let x = b[*i];
            *i += 1;
            v |= ((x & 0x7f) as u64) << s;
            if x & 0x80 == 0 {
                break;
            }
            s += 7;
        }
        v
    }
    let mut i = 0usize;
    while i < buf.len() {
        let tag = buf[i];
        i += 1;
        if tag != 0x0A || i >= buf.len() {
            break;
        }
        let n = varint(buf, &mut i) as usize;
        if i + n > buf.len() {
            break;
        }
        let m = &buf[i..i + n];
        i += n;
        let mut j = 0usize;
        let mut wx = String::new();
        let mut display = String::new();
        while j < m.len() {
            let t = m[j];
            j += 1;
            match t {
                0x0A => {
                    let l = varint(m, &mut j) as usize;
                    if j + l > m.len() {
                        break;
                    }
                    wx = String::from_utf8_lossy(&m[j..j + l]).to_string();
                    j += l;
                }
                0x12 => {
                    let l = varint(m, &mut j) as usize;
                    if j + l > m.len() {
                        break;
                    }
                    display = String::from_utf8_lossy(&m[j..j + l]).to_string();
                    j += l;
                }
                0x18 | 0x20 | 0x28 | 0x30 => {
                    varint(m, &mut j);
                }
                0x22 | 0x2A => {
                    let l = varint(m, &mut j) as usize;
                    if j + l > m.len() {
                        break;
                    }
                    j += l;
                }
                _ => break,
            }
        }
        if !wx.is_empty() && !display.is_empty() && display != wx {
            out.insert(wx, display);
        }
    }
}

pub fn dump_group(dec_dir: &Path, group_id: &str) -> Result<Vec<Msg>> {
    let cc_p = dec_dir.join("contact").join("contact.db");
    let cc = open(&cc_p)?;
    let tab = format!("Msg_{:x}", Md5::digest(group_id.as_bytes()));

    let mut nick: HashMap<String, String> = HashMap::new();
    {
        // 备注名优先于微信昵称：备注是用户日常认人的名字
        let mut st = cc.prepare("SELECT username, nick_name, remark FROM contact")?;
        let rows = st.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })?;
        for row in rows {
            let (u, n, rm) = row?;
            let nn = n.unwrap_or_default();
            let rr = rm.unwrap_or_default();
            let name = if rr.trim().is_empty() {
                if nn.is_empty() {
                    u.clone()
                } else {
                    nn
                }
            } else {
                rr
            };
            nick.insert(u, name);
        }
    }
    // 群昵称（微信群里显示的名字）藏在 chat_room.ext_buffer 里，比微信昵称更容易认人
    let mut group_nick: HashMap<String, String> = HashMap::new();
    {
        if let Ok(mut st) = cc.prepare("SELECT ext_buffer FROM chat_room WHERE username=?1") {
            if let Ok(rows) = st.query_map([group_id], |r| r.get::<_, Option<Vec<u8>>>(0)) {
                for row in rows.flatten().flatten() {
                    parse_chat_room_members(&row, &mut group_nick);
                }
            }
        }
    }

    let mut out = Vec::new();
    // 同一会话的表理论上只在一个分库；迁移残留可能重复，按 (local_id, ts) 去重
    let mut seen: std::collections::HashSet<(i64, i64)> = std::collections::HashSet::new();
    for msg_p in message_dbs(dec_dir) {
        let mc = match open(&msg_p) {
            Ok(c) => c,
            Err(_) => continue,
        };
        let exists: i64 = mc
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
                [&tab],
                |r| r.get(0),
            )
            .unwrap_or(0);
        if exists == 0 {
            continue;
        }
        // Name2Id 是分库级的：real_sender_id 必须用同库映射解析
        let mut n2id: HashMap<i64, String> = HashMap::new();
        if let Ok(mut st) = mc.prepare("SELECT rowid, user_name FROM Name2Id") {
            if let Ok(rows) = st.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))) {
                for row in rows.flatten() {
                    n2id.insert(row.0, row.1);
                }
            }
        }
        let mut st = match mc.prepare(&format!(
            "SELECT local_id, real_sender_id, create_time, local_type, compress_content, message_content FROM \"{tab}\" ORDER BY create_time"
        )) {
            Ok(s) => s,
            Err(_) => continue,
        };
        let rows = match st.query_map([], |r| {
            use rusqlite::types::ValueRef;
            let raw: Option<Vec<u8>> = match r.get_ref(5)? {
                ValueRef::Blob(b) => Some(b.to_vec()),
                ValueRef::Text(t) => Some(t.to_vec()),
                _ => None,
            };
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, Option<String>>(4)?,
                raw,
            ))
        }) {
            Ok(r) => r,
            Err(_) => continue,
        };
        for row in rows {
        let (local_id, sid, ts, lt, comp, raw) = row?;
        let mut body = String::new();
        if let Some(c) = comp {
            let c = c.trim().to_string();
            if !c.is_empty() {
                body = c;
            }
        }
        if body.is_empty() {
            if let Some(b) = raw {
                if let Some(t) = zstd_decompress(&b) {
                    body = t;
                } else if let Ok(t) = String::from_utf8(b) {
                    body = t;
                }
            }
        }
        // 音视频通话（base 50）：content 字段用  分隔
        if (lt & 0xFFFF_FFFF) == 50 && !body.is_empty() {
            let parts: Vec<&str> = body.split('').collect();
            let kind_txt = match parts.get(3).map(|x| x.trim()) {
                Some("0") => "视频通话",
                Some("1") => "语音通话",
                _ => "通话",
            };
            let dur: i64 = parts
                .get(4)
                .and_then(|x| x.trim().parse().ok())
                .unwrap_or(0);
            body = if dur > 0 {
                format!("[{kind_txt}] {}分{}秒", dur / 60, dur % 60)
            } else {
                format!("[{kind_txt}]")
            };
        }

        let base = lt & 0xFFFF_FFFF;
        // 微信 local_type 全表（base = lt & 0xFFFFFFFF）
        let (kind, parsed) = match base {
            1 => ("文本", true),
            3 => ("图片", true),
            34 => ("语音", true),
            37 => ("好友验证", true),
            40 => ("好友推荐", true),
            42 => ("名片", true),
            43 => ("视频", true),
            47 => ("表情", true),
            48 => ("位置", true),
            49 => ("卡片", true),
            50 => ("音视频通话", true),
            51 => ("状态", true),
            53 => ("视频号", true),
            62 => ("视频号", true),
            63 => ("直播", true),
            64 => ("直播", true),
            66 => ("微信运动", true),
            10000 => ("系统", true),
            10002 => ("撤回", true),
            10003 => ("系统", true),
            268445456 => ("群公告", true),
            268445457 => ("群待办", true),
            419430449 => ("红包", true),
            436207665 => ("红包", true),
            469762097 => ("转账", true),
            85983265 => ("小程序", true),
            872415281 => ("接龙", true),
            1040187441 => ("视频号直播", true),
            1231453057 => ("群接龙", true),
            _ => ("未识别", false),
        };
        body = strip_prefix(&body).to_string();
        let raw_len = body.len();
        // 表情消息：simplify 会丢掉 cdnurl，这里先从原始 XML 抓出来
        // 图片/视频本体大小：simplify 会丢掉 length 属性，这里先抓
        let media_length = {
            let base = lt & 0xFFFF_FFFF;
            if base == 3 || base == 43 {
                let n = crate::media_pull::xml_length(&body);
                if n > 0 {
                    Some(n)
                } else {
                    None
                }
            } else if body.contains("<appmsg") && xml_field(&body, "type") == "6" {
                xml_field(&body, "totallen")
                    .parse::<u64>()
                    .ok()
                    .filter(|n| *n > 0)
            } else {
                None
            }
        };
        let (sticker_md5, sticker_cdn) = if (lt & 0xFFFF_FFFF) == 47 {
            let md5 = xml_attr(&body, "emoji", "md5");
            let cdn = xml_attr(&body, "emoji", "cdnurl");
            (
                if md5.is_empty() { None } else { Some(md5) },
                if cdn.is_empty() {
                    None
                } else {
                    Some(html_unescape(&cdn))
                },
            )
        } else {
            (None, None)
        };
        let mut body = simplify(&body);
        if !parsed {
            let preview: String = body.chars().take(300).collect();
            body = format!(
                "[未识别的消息类型 local_type={base} (0x{base:x})，原始长度 {raw_len} 字节]
{preview}"
            );
        }
        // 系统消息里的 wxid 换成昵称
        if body.contains("wxid_") {
            for (wxid, name) in &nick {
                if body.contains(wxid.as_str()) {
                    body = body.replace(wxid.as_str(), name);
                }
            }
        }

        let sender_wx = n2id
            .get(&sid)
            .cloned()
            .unwrap_or_else(|| format!("id{sid}"));
        // 群昵称 > 备注名 > 微信昵称 > wxid
        let sender = group_nick
            .get(&sender_wx)
            .filter(|s| !s.is_empty())
            .or_else(|| nick.get(&sender_wx).filter(|s| !s.is_empty()))
            .cloned()
            .unwrap_or(sender_wx);

        let time = chrono::DateTime::from_timestamp(ts, 0)
            .map(|d| {
                d.with_timezone(&chrono::Local)
                    .format("%m-%d %H:%M")
                    .to_string()
            })
            .unwrap_or_default();
        // URL 提取：正文中的 http(s)://（卡片/链接/文本通用）
        let url = {
            let mut u: Option<String> = None;
            if body.contains("http://") || body.contains("https://") {
                if let Some(i) = body.find("http") {
                    let tail = &body[i..];
                    let end = tail
                        .find(|ch: char| {
                            ch.is_whitespace()
                                || ch == ')'
                                || ch == '）'
                                || ch == '>'
                                || ch == '"'
                                || ch == '\''
                        })
                        .unwrap_or(tail.len());
                    let cand = &tail[..end];
                    if cand.len() > 8 {
                        u = Some(cand.to_string());
                    }
                }
            }
            u
        };
        let file_name = if body.starts_with("[文件] ") {
            let rest = &body["[文件] ".len()..];
            // 只剥离末尾的大小，保留“报告 (终稿).xlsx”这类文件名。
            let name = rest
                .rsplit_once(" (")
                .and_then(|(name, suffix)| {
                    let size = suffix.strip_suffix(')')?;
                    let number = ["MB", "KB", "B"]
                        .iter()
                        .find_map(|unit| size.strip_suffix(unit))?;
                    number.parse::<f64>().ok().map(|_| name)
                })
                .unwrap_or(rest)
                .trim()
                .to_string();
            if name.is_empty() {
                None
            } else {
                Some(name)
            }
        } else {
            None
        };
        if !seen.insert((local_id, ts)) {
            continue;
        }
        out.push(Msg {
            local_id,
            time,
            ts,
            sender,
            kind: kind.to_string(),
            body,
            file_name,
            url,
            raw_type: lt,
            parsed,
            sticker_md5,
            sticker_cdn,
            media_length,
        });
        } // for row
    } // for msg_p
    out.sort_by(|a, b| a.ts.cmp(&b.ts).then(a.local_id.cmp(&b.local_id)));
    Ok(out)
}

/// 单条消息的完整原始记录（供「源文件」查看）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MsgRaw {
    pub local_id: i64,
    pub server_id: i64,
    pub local_type: i64,
    pub sort_seq: i64,
    pub real_sender_id: i64,
    pub sender: String,
    pub create_time: i64,
    pub create_time_text: String,
    pub status: i64,
    pub server_seq: i64,
    /// 原始 XML / 文本（zstd 已解压）
    pub raw_text: String,
    /// message_content 原始字节（十六进制，截断 4KB）
    pub raw_hex: String,
    /// compress_content 原始值
    pub compress_content: String,
    /// packed_info_data 原始值
    pub packed_info: String,
    /// 消息所属表名
    pub table: String,
    /// 该条消息关联的本地媒体文件（绝对路径，换行分隔）
    pub media_files: String,
}

/// 查一条消息的全部原始字段
pub fn dump_msg_raw(dec_dir: &Path, group_id: &str, local_id: i64) -> Result<MsgRaw> {
    let cc_p = dec_dir.join("contact").join("contact.db");
    let tab = format!("Msg_{:x}", Md5::digest(group_id.as_bytes()));
    // 消息可能落在任一分库：找第一个既含该表、又确实存在这条 local_id 的分库
    let mut found: Option<rusqlite::Connection> = None;
    for p in message_dbs(dec_dir) {
        let Ok(c) = open(&p) else { continue };
        let exists: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
                [&tab],
                |r| r.get(0),
            )
            .unwrap_or(0);
        if exists == 0 {
            continue;
        }
        let hit: i64 = c
            .query_row(
                &format!("SELECT COUNT(*) FROM \"{tab}\" WHERE local_id=?1"),
                [local_id],
                |r| r.get(0),
            )
            .unwrap_or(0);
        if hit > 0 {
            found = Some(c);
            break;
        }
    }
    let mc = match found {
        Some(c) => c,
        None => return Err(anyhow!("消息表不存在或该 local_id 不在任何分库: {tab}")),
    };

    let mut sender_name = HashMap::new();
    if let Ok(cc) = open(&cc_p) {
        // 备注名（remark）是用户日常认人的名字，优先于微信昵称
        if let Ok(mut st) = cc.prepare("SELECT username, nick_name, remark FROM contact") {
            if let Ok(rows) = st.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ))
            }) {
                for row in rows.flatten() {
                    let nick = row.1.unwrap_or_default();
                    let remark = row.2.unwrap_or_default();
                    let name = if remark.trim().is_empty() {
                        nick
                    } else {
                        remark
                    };
                    sender_name.insert(row.0, name);
                }
            }
        }
    }
    let mut n2id: HashMap<i64, String> = HashMap::new();
    if let Ok(mut st) = mc.prepare("SELECT rowid, user_name FROM Name2Id") {
        if let Ok(rows) = st.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))) {
            for row in rows.flatten() {
                n2id.insert(row.0, row.1);
            }
        }
    }

    let sql = format!(
        "SELECT local_id, server_id, local_type, sort_seq, real_sender_id, create_time,
                status, server_seq, compress_content, message_content, packed_info_data, source
         FROM \"{tab}\" WHERE local_id = ?1"
    );
    let mut st = mc.prepare(&sql)?;
    let row = st.query_row([local_id], |r| {
        use rusqlite::types::ValueRef;
        let comp = match r.get_ref(8)? {
            ValueRef::Text(t) => String::from_utf8_lossy(t).to_string(),
            ValueRef::Blob(b) => String::from_utf8_lossy(b).to_string(),
            _ => String::new(),
        };
        let content_bytes = match r.get_ref(9)? {
            ValueRef::Blob(b) => b.to_vec(),
            ValueRef::Text(t) => t.to_vec(),
            _ => Vec::new(),
        };
        let packed = match r.get_ref(10)? {
            ValueRef::Blob(b) => hex::encode(&b[..b.len().min(256)]),
            ValueRef::Text(t) => String::from_utf8_lossy(t).to_string(),
            _ => String::new(),
        };
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, Option<i64>>(1)?.unwrap_or(0),
            r.get::<_, i64>(2)?,
            r.get::<_, Option<i64>>(3)?.unwrap_or(0),
            r.get::<_, Option<i64>>(4)?.unwrap_or(0),
            r.get::<_, i64>(5)?,
            r.get::<_, Option<i64>>(6)?.unwrap_or(0),
            r.get::<_, Option<i64>>(7)?.unwrap_or(0),
            comp,
            content_bytes,
            packed,
        ))
    })?;

    let (
        lid,
        server_id,
        local_type,
        sort_seq,
        real_sender_id,
        create_time,
        status,
        server_seq,
        comp,
        content_bytes,
        packed,
    ) = row;

    // 解开 zstd
    let mut raw_text = comp.clone();
    if raw_text.trim().is_empty() && !content_bytes.is_empty() {
        if content_bytes.len() >= 4 && content_bytes[..4] == [0x28, 0xb5, 0x2f, 0xfd] {
            match zstd::stream::decode_all(&content_bytes[..]) {
                Ok(v) => raw_text = String::from_utf8_lossy(&v).to_string(),
                Err(_) => {
                    let mut out = Vec::new();
                    let mut cur = std::io::Cursor::new(&content_bytes[..]);
                    if zstd::stream::copy_decode(&mut cur, &mut out).is_ok() {
                        raw_text = String::from_utf8_lossy(&out).to_string();
                    }
                }
            }
        } else {
            raw_text = String::from_utf8_lossy(&content_bytes).to_string();
        }
    }
    if let Some(rest) = raw_text.find(":\n") {
        if rest < 80 {
            raw_text = raw_text[rest + 2..].to_string();
        }
    }

    let raw_hex = hex::encode(&content_bytes[..content_bytes.len().min(4096)]);

    let sender_wx = n2id.get(&real_sender_id).cloned().unwrap_or_default();
    let sender = if sender_wx.is_empty() {
        group_id.to_string()
    } else {
        sender_name
            .get(&sender_wx)
            .filter(|s| !s.is_empty())
            .cloned()
            .unwrap_or(sender_wx)
    };

    let create_time_text = chrono::DateTime::from_timestamp(create_time, 0)
        .map(|d| {
            d.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M:%S")
                .to_string()
        })
        .unwrap_or_default();

    // 关联媒体文件（db_storage 由 dec_dir 反推不可靠，改从配置取）
    let mut media = Vec::new();
    if let Some(db_storage) = crate::config::db_storage_for_dec(dec_dir) {
        for p in crate::media::find_media_all(&db_storage, dec_dir, group_id, local_id) {
            media.push(p.to_string_lossy().to_string());
        }
    }

    Ok(MsgRaw {
        local_id: lid,
        server_id,
        local_type,
        sort_seq,
        real_sender_id,
        sender,
        create_time,
        create_time_text,
        status,
        server_seq,
        raw_text,
        raw_hex,
        compress_content: comp,
        packed_info: packed,
        table: tab,
        media_files: media.join("\n"),
    })
}

// 聊天气泡用分隔符分列显示引用，提炼正文只传可读的原文和回复。
fn timeline_body(body: &str) -> std::borrow::Cow<'_, str> {
    if let Some(rest) = body.strip_prefix("[引用] ") {
        let mut fields = rest.splitn(3, '\u{1f}');
        if let (Some(sender), Some(original), Some(reply)) =
            (fields.next(), fields.next(), fields.next())
        {
            let who = if sender == "@" {
                String::new()
            } else {
                format!("{sender}：")
            };
            return format!("[引用] {who}{original} → {reply}").into();
        }
    }
    body.into()
}

pub fn render_timeline(msgs: &[Msg]) -> String {
    msgs.iter()
        .map(|m| {
            let mut line = format!(
                "[{}] {} [{}] {}",
                m.time,
                m.sender,
                m.kind,
                timeline_body(&m.body)
            );
            if let Some(f) = &m.file_name {
                line.push_str(&format!(" <文件:{f}>"));
            }
            if let Some(u) = &m.url {
                line.push_str(&format!(" <链接:{u}>"));
            }
            line
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// 按时间范围过滤（时间戳，含边界）
pub fn filter_by_time(msgs: &[Msg], from: Option<i64>, to: Option<i64>) -> Vec<Msg> {
    msgs.iter()
        .filter(|m| {
            from.map(|f| m.ts >= f).unwrap_or(true) && to.map(|t| m.ts <= t).unwrap_or(true)
        })
        .cloned()
        .collect()
}

/// 批量取头像（head_image.db 明文 jpg/png → base64）
pub fn get_avatars(dec_dir: &Path, usernames: &[String]) -> Result<HashMap<String, String>> {
    use base64::Engine;
    let con = open(&dec_dir.join("head_image").join("head_image.db"))?;
    let mut out = HashMap::new();
    let mut st = con.prepare("SELECT image_buffer FROM head_image WHERE username=?1")?;
    for u in usernames {
        if let Ok(blob) = st.query_row([u], |r| r.get::<_, Vec<u8>>(0)) {
            out.insert(
                u.clone(),
                base64::engine::general_purpose::STANDARD.encode(&blob),
            );
        }
    }
    Ok(out)
}

// ---------------- 账号自身资料（昵称 / 微信号 / 头像） ----------------

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct AccountProfile {
    /// 微信昵称
    pub nickname: Option<String>,
    /// 微信号（alias）
    pub alias: Option<String>,
    /// 真实 wxid
    pub wxid: Option<String>,
    /// 头像 JPEG 的 base64（不含 data: 前缀）
    pub avatar: Option<String>,
}

/// 账号目录名 → 候选登录名。
/// 微信 4.x 目录形如 `<wxid 或微信号>_<4 位十六进制>`，也可能是裸名。
fn account_name_candidates(acc_name: &str) -> Vec<String> {
    let mut v = vec![acc_name.to_string()];
    if let Some((base, suffix)) = acc_name.rsplit_once('_') {
        let is_hex4 = suffix.len() == 4 && suffix.chars().all(|c| c.is_ascii_hexdigit());
        if is_hex4 && !base.is_empty() {
            v.push(base.to_string());
        }
    }
    v
}

fn clean_name(s: Option<String>) -> Option<String> {
    s.map(|x| x.trim().to_string())
        .filter(|x| !x.is_empty() && x != "null" && x != "undefined")
}

/// 读取某个账号自己的昵称 / 微信号 / wxid / 头像。
/// 依赖已解密目录：contact/contact.db、head_image/head_image.db，sns/sns.db 用于反查自己的 wxid。
pub fn account_profile(dec_dir: &Path, acc_name: &str) -> AccountProfile {
    use base64::Engine;

    let mut cands = account_name_candidates(acc_name);
    let mut seen: std::collections::HashSet<String> = cands.iter().cloned().collect();

    // 朋友圈时间线游标表只记录本人的账号，能补出真实 wxid（目录名是微信号时尤其有用）
    let mut self_wxids: Vec<String> = Vec::new();
    if let Ok(con) = rusqlite::Connection::open(dec_dir.join("sns").join("sns.db")) {
        if let Ok(mut st) =
            con.prepare("SELECT DISTINCT user_name FROM SnsUserTimeLineBreakFlagV2 LIMIT 8")
        {
            if let Ok(rows) = st.query_map([], |r| r.get::<_, String>(0)) {
                for u in rows.flatten() {
                    if u.starts_with("wxid_") && !self_wxids.contains(&u) {
                        self_wxids.push(u.clone());
                    }
                    if seen.insert(u.clone()) {
                        cands.push(u);
                    }
                }
            }
        }
    }

    let mut prof = AccountProfile::default();
    /// 命中的本人 contact 记录里的 username —— 头像要优先按这个键找
    let mut hit_key: Option<String> = None;

    // contact.db：按 username / alias 命中，优先 username 精确匹配目录名，其次去后缀名，最后 alias
    if let Ok(con) = open(&dec_dir.join("contact").join("contact.db")) {
        let marks = vec!["?"; cands.len()].join(",");
        let sql = format!(
            "SELECT username, alias, nick_name FROM contact WHERE username IN ({marks}) OR alias IN ({marks})"
        );
        let mut rows_data: Vec<(String, String, String)> = Vec::new();
        if let Ok(mut st) = con.prepare(&sql) {
            let params = cands
                .iter()
                .map(|s| s.as_str())
                .chain(cands.iter().map(|s| s.as_str()));
            if let Ok(rows) = st.query_map(rusqlite::params_from_iter(params), |r| {
                Ok((
                    r.get::<_, String>(0).unwrap_or_default(),
                    r.get::<_, Option<String>>(1)
                        .unwrap_or_default()
                        .unwrap_or_default(),
                    r.get::<_, Option<String>>(2)
                        .unwrap_or_default()
                        .unwrap_or_default(),
                ))
            }) {
                rows_data.extend(rows.flatten());
            }
        }
        // 排序判据：**目录登录名优先**。微信 4.x 账号目录是 `<登录账号>_<4位hex>`，
        // 登录账号一定等于 contact 里本人记录的 username。contact 里还可能残留
        // 「自己扫码加自己」的非好友条目（local_type=0），昵称/头像都是旧的，
        // 朋友圈游标表的 wxid 也可能指向那条旧记录 —— 所以它们只作为兜底，
        // 只有目录名完全对不上时才用。
        let login = {
            let mut l = acc_name;
            if let Some((base, suffix)) = acc_name.rsplit_once('_') {
                if suffix.len() == 4
                    && suffix.chars().all(|c| c.is_ascii_hexdigit())
                    && !base.is_empty()
                {
                    l = base;
                }
            }
            l
        };
        let rank = |u: &str, a: &str| -> u8 {
            if u == login {
                return 0;
            }
            if u == acc_name {
                return 1;
            }
            if a == login || a == acc_name {
                return 2;
            }
            if self_wxids.iter().any(|w| w == u) {
                return 3;
            }
            if u.starts_with("wxid_") {
                return 4;
            }
            5
        };
        rows_data.sort_by_key(|(u, a, _)| rank(u, a));
        if let Some((u, a, nick)) = rows_data
            .iter()
            .find(|(_, _, n)| clean_name(Some(n.clone())).is_some())
            .cloned()
            .or_else(|| rows_data.first().cloned())
        {
            // 命中的这条记录就是本人：username 是登录标识，alias 是当前微信号
            prof.nickname = clean_name(Some(nick));
            if u.starts_with("wxid_") {
                prof.wxid = Some(u.clone());
            }
            let alias = clean_name(Some(a)).filter(|x| x != &u && x != login);
            if alias.is_some() {
                prof.alias = alias;
            }
            hit_key = Some(u);
        }
    }

    // 目录名本身就是 wxid，或微信号未在 contact 表出现时补 alias
    if prof.wxid.is_none() {
        let base = account_name_candidates(acc_name);
        if let Some(b) = base.iter().find(|c| c.starts_with("wxid_")) {
            prof.wxid = Some(b.clone());
        }
    }
    // 仍是 de 微信号形式（改过微信号的老账号）：真实 wxid 只能从朋友圈游标表补
    if prof.wxid.is_none() {
        if let Some(w) = self_wxids.first() {
            prof.wxid = Some(w.clone());
        }
    }
    if prof.alias.is_none() {
        let names = account_name_candidates(acc_name);
        // 优先用去掉 4 位后缀的登录名，其次完整目录名（都不像 wxid 才当作微信号展示）
        if let Some(b) = names
            .iter()
            .skip(1)
            .find(|c| !c.starts_with("wxid_"))
            .or_else(|| names.iter().find(|c| !c.starts_with("wxid_")))
        {
            prof.alias = Some(b.clone());
        }
    }

    // 头像：按候选键逐个尝试。**本人记录的 username 排第一**，其次微信号，
    // 最后才是 wxid / 目录名 —— contact 里旧记录（自己加自己）的键可能也有头像，
    // 排在 wxid 前面会把旧头像当成当前头像。
    let mut avatar_keys: Vec<String> = Vec::new();
    if let Some(k) = &hit_key {
        avatar_keys.push(k.clone());
    }
    if let Some(a) = &prof.alias {
        avatar_keys.push(a.clone());
    }
    for c in account_name_candidates(acc_name) {
        if !avatar_keys.contains(&c) {
            avatar_keys.push(c);
        }
    }
    if let Some(w) = &prof.wxid {
        if !avatar_keys.contains(w) {
            avatar_keys.push(w.clone());
        }
    }
    if let Ok(con) = rusqlite::Connection::open(dec_dir.join("head_image").join("head_image.db")) {
        if let Ok(mut st) =
            con.prepare("SELECT image_buffer FROM head_image WHERE username=?1 LIMIT 1")
        {
            for key in avatar_keys {
                if let Ok(blob) = st.query_row([key], |r| r.get::<_, Vec<u8>>(0)) {
                    if !blob.is_empty() {
                        prof.avatar = Some(base64::engine::general_purpose::STANDARD.encode(&blob));
                        break;
                    }
                }
            }
        }
    }

    prof
}

#[cfg(test)]
mod tests {
    use super::simplify;

    #[test]
    fn quote_with_empty_content_tag_does_not_leak_xml() {
        // 微信 4.x 引用卡片：appmsg 先有一个空 <content />，真内容是 refermsg/content。
        // 旧实现会把 <content /> 到 refermsg 的 </content> 之间整段 XML 当前内容。
        let xml = r#"<?xml version="1.0"?>
<msg><appmsg><title>可以展开聊聊</title><type>57</type><content /><contentattr>0</contentattr>
<url /><lowurl /><dataurl /><appattach><totallen>0</totallen></appattach>
<refermsg><type>1</type><displayname>城市过客</displayname>
<content>@徐宁 一，明信片的规格太大</content></refermsg></appmsg></msg>"#;
        let body = simplify(xml);
        assert_eq!(
            body,
            "[引用] @城市过客\u{1f}@徐宁 一，明信片的规格太大\u{1f}可以展开聊聊"
        );
        assert_eq!(
            super::timeline_body(&body),
            "[引用] @城市过客：@徐宁 一，明信片的规格太大 → 可以展开聊聊"
        );
    }

    #[test]
    fn quote_of_image_shows_placeholder() {
        let xml = r#"<msg><appmsg><title>看这个</title><type>57</type><refermsg><type>3</type><displayname>小王</displayname>
<content>小王: &lt;?xml version="1.0"?&gt;&lt;msg&gt;&lt;img aeskey="x" /&gt;&lt;/msg&gt;</content></refermsg></appmsg></msg>"#;
        let body = simplify(xml);
        assert_eq!(body, "[引用] @小王\u{1f}[图片]\u{1f}看这个");
        assert_eq!(super::timeline_body(&body), "[引用] @小王：[图片] → 看这个");
    }

    #[test]
    fn attachment_title_decodes_entities_and_keeps_parentheses() {
        let xml = r#"<msg><appmsg><title>&#x8003;&#21220; &amp; 工资 (终稿).xlsx</title><type>6</type><appattach><totallen>2048</totallen></appattach></appmsg></msg>"#;
        assert_eq!(simplify(xml), "[文件] 考勤 & 工资 (终稿).xlsx (2KB)");
    }

    #[test]
    fn session_kind_distinguishes_private_group_and_official() {
        use super::session_kind;
        assert_eq!(session_kind("wxid_abc"), "private");
        assert_eq!(session_kind("aaa_0310"), "private");
        assert_eq!(session_kind("12345@chatroom"), "group");
        assert_eq!(session_kind("gh_1234"), "official");
        assert_eq!(session_kind("x@openim"), "openim");
    }

    #[test]
    fn chat_record_lists_items() {
        let xml = r#"<msg><appmsg><title>群聊的聊天记录</title><type>19</type>
<des>张三: 第一句
李四: 第二句</des><recorditem><![CDATA[<recordinfo><desc>x</desc><datalist count="2"></datalist></recordinfo>]]></recorditem></appmsg></msg>"#;
        assert_eq!(
            simplify(xml),
            "[聊天记录] 群聊的聊天记录（2 条）\n1. 张三: 第一句\n2. 李四: 第二句"
        );
    }

    #[test]
    fn message_dbs_finds_all_shards_and_skips_sidecars() {
        let base = std::env::temp_dir().join(format!("wxdb-shards-{}", std::process::id()));
        let dir = base.join("message");
        std::fs::create_dir_all(&dir).unwrap();
        for f in [
            "message_0.db",
            "message_2.db",
            "message_1.db",
            "biz_message_0.db",
            "biz_message_1.db",
            "message_fts.db",
            "message_resource.db",
            "media_0.db",
            "message_0.db-wal",
        ] {
            std::fs::write(dir.join(f), b"").unwrap();
        }
        let got: Vec<String> = super::message_dbs(&base)
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().to_string())
            .collect();
        assert_eq!(
            got,
            vec![
                "message_0.db",
                "message_1.db",
                "message_2.db",
                "biz_message_0.db",
                "biz_message_1.db"
            ]
        );
        std::fs::remove_dir_all(&base).ok();
    }
}
