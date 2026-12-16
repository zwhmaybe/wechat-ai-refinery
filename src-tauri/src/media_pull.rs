// 缺失媒体清单 + 新下载检测
//
// 背景：微信的图片/视频走 mars 的 mmtls 加密通道（见 guard.rs 的风险审计），
// 第三方无法自行下载。可行路径是「让微信自己下载，我们只检测并读取」。
// 本模块提供：
//   1. missing_media   —— 列出某会话所有本地缺失的图片/视频，带可定位信息
//   2. check_new_media —— 轮询 msg/video 目录，发现微信新下载的文件并反查消息
use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::db;
use crate::media;

// ---------------- 微信 resource 类型（实测 4.2.1.52）----------------
// MessageResourceDetail.type 的语义，必须按 type 精确匹配，
// 否则会把「缩略图/封面」的 size 当成「本体」的 size，产生永远匹配不上的假缺失。
/// 图片原图（→ attach 下无后缀 .dat）
const RESTYPE_IMG_ORIGIN: i64 = 131073; // 0x20001
/// 图片缩略图（→ _t.dat）
const RESTYPE_IMG_THUMB: i64 = 262145; // 0x40001
/// 视频本体（→ msg/video/*.mp4）
const RESTYPE_VIDEO_ORIGIN: i64 = 131074; // 0x20002
/// 视频封面（→ msg/video/*.jpg）
const RESTYPE_VIDEO_THUMB: i64 = 196610; // 0x30002

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct MissingItem {
    pub local_id: i64,
    pub kind: String,
    pub time: String,
    pub sender: String,
    /// 期望大小（真·本体），人类可读
    pub size_hint: String,
    /// 期望大小原始字节数（排序用，避免 KB/MB 混比）
    pub size_bytes: u64,
    /// 视频/图片有没有缩略图或封面可看
    pub has_cover: bool,
    /// 只有缩略图/封面、本体没下（微信里看到的是模糊版）
    pub only_thumb: bool,
    /// 正文摘要（图片是尺寸/md5，视频是时长）
    pub detail: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MissingReport {
    pub session_name: String,
    pub items: Vec<MissingItem>,
    pub images_missing: usize,
    pub videos_missing: usize,
    /// 完全缺失（连缩略图/封面都没有）
    pub totally_missing: usize,
    /// 仅缩略图/封面（能看但模糊 / 能看封面不能播）
    pub thumb_only: usize,
    pub video_dir: String,
    pub attach_dir: String,
}

fn human_size(b: u64) -> String {
    const K: u64 = 1024;
    if b >= K * K * K {
        format!("{:.1}GB", b as f64 / (K * K * K) as f64)
    } else if b >= K * K {
        format!("{:.1}MB", b as f64 / (K * K) as f64)
    } else if b >= K {
        format!("{}KB", b / K)
    } else {
        format!("{b}B")
    }
}

fn is_mp4(p: &Path) -> bool {
    p.extension()
        .map(|e| e.eq_ignore_ascii_case("mp4"))
        .unwrap_or(false)
}

/// 按 (chat_id, local_id, type) 精确取资源 size（同一 type 取最大）。
/// chat_id 必不可少：`message_local_id` 每个会话各自从 1 开始编，
/// 只按 local_id 查会串到别的会话。
fn resource_size_by_type(dec: &Path, chat_id: i64, local_id: i64, type_: i64) -> Option<i64> {
    let con = rusqlite::Connection::open(dec.join("message").join("message_resource.db")).ok()?;
    con.query_row(
        "SELECT MAX(d.size) FROM MessageResourceDetail d
         JOIN MessageResourceInfo i ON d.message_id = i.message_id
         WHERE i.chat_id = ?1 AND i.message_local_id = ?2 AND d.type = ?3 AND d.size > 0",
        rusqlite::params![chat_id, local_id, type_],
        |r| r.get::<_, Option<i64>>(0),
    )
    .ok()
    .flatten()
}

/// 从媒体消息正文里取 XML 的 length 属性（视频/图片本体大小）。
/// 微信在**本体未下载**时也可能不下发 resource 记录，但 XML `length` 是准的。
pub fn xml_length(body: &str) -> u64 {
    // 形如 length="650563"
    // 必须要求词边界：图片 XML 里 cdnthumblength 排在 length 之前，
    // 不判边界会把缩略图大小误当成本体大小。
    let mut rest = body;
    while let Some(i) = rest.find("length") {
        let prev = rest[..i].chars().last();
        let boundary = match prev {
            None => true,
            Some(c) => c.is_whitespace() || c == '<' || c == '"' || c == '\'',
        };
        if !boundary {
            rest = &rest[i + 6..];
            continue;
        }
        let after = rest[i + 6..].trim_start();
        if let Some(v) = after.strip_prefix('=') {
            let v = v.trim_start();
            if let Some(q) = v.chars().next() {
                if q == '"' || q == '\'' {
                    let inner = &v[1..];
                    if let Some(e) = inner.find(q) {
                        let num = inner[..e].trim();
                        if let Ok(n) = num.parse::<u64>() {
                            return n;
                        }
                    }
                }
            }
        }
        rest = &rest[i + 6..];
    }
    0
}

fn session_display_name(dec: &Path, group_id: &str) -> String {
    rusqlite::Connection::open(dec.join("contact").join("contact.db"))
        .ok()
        .and_then(|c| {
            c.query_row(
                "SELECT COALESCE(NULLIF(remark,''), nick_name, username) FROM contact WHERE username=?1",
                [group_id],
                |r| r.get::<_, String>(0),
            )
            .ok()
        })
        .unwrap_or_else(|| group_id.to_string())
}

/// 视频是否有翻盖（本地 .jpg 封面）
fn video_has_cover(dbp: &Path, dec: &Path, chat_id: i64, local_id: i64, body: &str) -> bool {
    let vdir = match dbp.parent() {
        Some(p) => p.join("msg").join("video"),
        None => return false,
    };
    let mut files: Vec<(u64, PathBuf)> = Vec::new();
    media::collect_files_pub(&vdir, &mut files, 0);
    let mut sizes: HashSet<i64> = HashSet::new();
    if let Some(s) = resource_size_by_type(dec, chat_id, local_id, RESTYPE_VIDEO_THUMB) {
        sizes.insert(s);
    }
    for (fsz, p) in &files {
        if p.extension()
            .map(|e| e.eq_ignore_ascii_case("jpg"))
            .unwrap_or(false)
            && sizes.contains(&(*fsz as i64))
        {
            return true;
        }
    }
    // 回退：XML md5 当文件名
    if let Some(md5) = body.split("md5=").nth(1) {
        return media::find_video_thumb(dbp, md5.trim()).is_some();
    }
    false
}

/// 一条媒体消息的「本地是否已下载本体」判定结果
struct LocalState {
    /// 本体在本地
    origin_ok: bool,
    /// 只有缩略图/封面
    only_thumb: bool,
    /// 本体期望大小（字节）
    origin_size: u64,
    /// 有封面/缩略图可看
    has_thumb: bool,
}

/// 判定本地状态。所有 size 匹配都**按 resource type 精确对齐**：
/// - 图片原图 type=131073 ↔ attach 下无后缀 .dat
/// - 图片缩略图 type=262145 ↔ _t.dat
/// - 视频本体 type=131074 ↔ msg/video/*.mp4
/// - 视频封面 type=196610 ↔ msg/video/*.jpg
fn evaluate_local(
    dbp: &Path,
    dec: &Path,
    chat_id: i64,
    local_id: i64,
    is_video: bool,
    body: &str,
    media_length: Option<u64>,
    attach_origin: &HashSet<i64>,
    attach_thumb: &HashSet<i64>,
    video_mp4: &HashSet<i64>,
    video_jpg: &HashSet<i64>,
) -> LocalState {
    let origin_type = if is_video {
        RESTYPE_VIDEO_ORIGIN
    } else {
        RESTYPE_IMG_ORIGIN
    };
    let thumb_type = if is_video {
        RESTYPE_VIDEO_THUMB
    } else {
        RESTYPE_IMG_THUMB
    };
    let origin_res = resource_size_by_type(dec, chat_id, local_id, origin_type);
    let thumb_res = resource_size_by_type(dec, chat_id, local_id, thumb_type);

    // 本体期望大小：resource 有就用（最准），否则退回原始 XML length
    let xml_len = media_length.unwrap_or(0);
    let origin_size = origin_res.unwrap_or(0).max(0) as u64;
    let origin_size = if origin_size > 0 {
        origin_size
    } else {
        xml_len
    };

    let (origin_bucket, thumb_bucket) = if is_video {
        (video_mp4, video_jpg)
    } else {
        (attach_origin, attach_thumb)
    };
    // 本体在本地：resource 记录的 origin size 命中本地同类型文件
    let origin_ok = match origin_res {
        Some(s) => origin_bucket.contains(&s),
        // 没有 origin resource 记录时，用 XML length 兜底比对（允许 ±2KB 封装误差）
        None => {
            let want = media_length.unwrap_or(0);
            want > 0
                && origin_bucket
                    .iter()
                    .any(|s| (*s as i64 - want as i64).abs() <= 2048)
        }
    };
    let has_thumb = match thumb_res {
        Some(s) => thumb_bucket.contains(&s),
        None => is_video && video_has_cover(dbp, dec, chat_id, local_id, body),
    };
    LocalState {
        origin_ok,
        only_thumb: !origin_ok && has_thumb,
        origin_size,
        has_thumb,
    }
}

pub fn build_missing_report(
    dbp: &Path,
    dec: &Path,
    group_id: &str,
) -> Result<MissingReport, String> {
    let msgs = db::dump_group(dec, group_id).map_err(|e| e.to_string())?;
    let mut items = Vec::new();
    let mut images_missing = 0usize;
    let mut videos_missing = 0usize;

    // 一次性建索引（避免每条消息都遍历磁盘）
    let acc = dbp.parent().ok_or("找不到账号目录")?;
    let attach_all = sizes_by_ext(&acc.join("msg").join("attach"), &["dat"]);
    let video_mp4 = sizes_by_ext(&acc.join("msg").join("video"), &["mp4"]);
    let video_jpg = sizes_by_ext(&acc.join("msg").join("video"), &["jpg", "png"]);
    // 图片的「原图」桶 = attach 里有 size 的 .dat，但要排除纯缩略图。
    // 无法只靠 size 区分 _t.dat 与无后缀 .dat，所以额外按文件名建一个「非缩略图」集合。
    let attach_origin =
        sizes_by_ext_excluding(&acc.join("msg").join("attach"), &["dat"], Some("_t.dat"));
    let attach_thumb = attach_all
        .difference(&attach_origin)
        .copied()
        .collect::<HashSet<i64>>();

    let chat_id =
        media::chat_id_of(dec, group_id).ok_or("找不到该会话的 chat_id（会话可能已被删除）")?;

    for m in &msgs {
        let is_video = match m.kind.as_str() {
            "图片" => false,
            "视频" => true,
            _ => continue,
        };
        let st = evaluate_local(
            dbp,
            dec,
            chat_id,
            m.local_id,
            is_video,
            &m.body,
            m.media_length,
            &attach_origin,
            &attach_thumb,
            &video_mp4,
            &video_jpg,
        );
        if st.origin_ok {
            continue;
        }
        if is_video {
            videos_missing += 1;
        } else {
            images_missing += 1;
        }
        items.push(MissingItem {
            local_id: m.local_id,
            kind: m.kind.clone(),
            time: m.time.clone(),
            sender: m.sender.clone(),
            size_hint: if st.origin_size > 0 {
                human_size(st.origin_size)
            } else {
                String::new()
            },
            size_bytes: st.origin_size,
            has_cover: st.has_thumb,
            only_thumb: st.only_thumb,
            detail: m.body.chars().take(60).collect(),
        });
    }

    // 排序：完全缺失（连缩略图都没有）优先，其余按体积降序
    items.sort_by(|a, b| {
        a.only_thumb
            .cmp(&b.only_thumb)
            .then_with(|| b.size_bytes.cmp(&a.size_bytes))
    });

    let acc = dbp.parent();
    let totally_missing = items.iter().filter(|i| !i.only_thumb).count();
    let thumb_only = items.len() - totally_missing;
    Ok(MissingReport {
        session_name: session_display_name(dec, group_id),
        items,
        images_missing,
        videos_missing,
        totally_missing,
        thumb_only,
        video_dir: acc
            .map(|p| p.join("msg").join("video").to_string_lossy().to_string())
            .unwrap_or_default(),
        attach_dir: acc
            .map(|p| p.join("msg").join("attach").to_string_lossy().to_string())
            .unwrap_or_default(),
    })
}

// ---------------- 跨会话总览 ----------------

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionMissing {
    pub session_id: String,
    pub session_name: String,
    pub kind: String,
    pub images_missing: usize,
    pub videos_missing: usize,
    /// 缺失媒体总大小（字节），用于排序
    pub total_bytes: u64,
    /// 总大小的人类可读形式
    pub total_hint: String,
    /// 视频上限几张有封面（有封面的至少能看个大概）
    pub videos_with_cover: usize,
    /// 完全缺失项数
    pub totally_missing: usize,
    /// 仅缩略图/封面项数
    pub thumb_only: usize,
    pub items: Vec<MissingItem>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AllMissingSummary {
    pub sessions_scanned: usize,
    pub sessions_with_missing: usize,
    pub total_images_missing: usize,
    pub total_videos_missing: usize,
    /// 全局：完全缺失项数
    pub total_totally_missing: usize,
    /// 全局：仅缩略图/封面项数
    pub total_thumb_only: usize,
    pub total_bytes: u64,
    pub total_hint: String,
    pub per_session: Vec<SessionMissing>,
}

/// 一次性读出 message_resource 的 `(local_id, type) -> size` 索引。
/// 必须带 type：同一消息的「本体」和「缩略图」是两条记录，混用会误判。
fn load_resource_sizes_by_type(dec: &Path) -> std::collections::HashMap<(i64, i64, i64), i64> {
    let mut out: std::collections::HashMap<(i64, i64, i64), i64> = Default::default();
    let Ok(con) = rusqlite::Connection::open(dec.join("message").join("message_resource.db"))
    else {
        return out;
    };
    let Ok(mut st) = con.prepare(
        "SELECT i.chat_id, i.message_local_id, d.type, MAX(d.size) FROM MessageResourceDetail d
         JOIN MessageResourceInfo i ON d.message_id = i.message_id
         WHERE d.size > 0
         GROUP BY i.chat_id, i.message_local_id, d.type",
    ) else {
        return out;
    };
    if let Ok(rows) = st.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, i64>(3)?,
        ))
    }) {
        for row in rows.flatten() {
            out.insert((row.0, row.1, row.2), row.3);
        }
    }
    out
}

/// 收集某目录下所有文件的 size 集合（按扩展名过滤）
fn sizes_by_ext(dir: &Path, exts: &[&str]) -> HashSet<i64> {
    let mut files: Vec<(u64, PathBuf)> = Vec::new();
    media::collect_files_pub(dir, &mut files, 0);
    files
        .into_iter()
        .filter(|(_, p)| {
            p.extension()
                .map(|e| {
                    let e = e.to_string_lossy().to_lowercase();
                    exts.iter().any(|x| *x == e)
                })
                .unwrap_or(false)
        })
        .map(|(s, _)| s as i64)
        .collect()
}

/// 收集 size 集合，可选排除某个文件名后缀（用于把 _t.dat 缩略图剔出「原图」桶）
fn sizes_by_ext_excluding(dir: &Path, exts: &[&str], exclude_suffix: Option<&str>) -> HashSet<i64> {
    let mut files: Vec<(u64, PathBuf)> = Vec::new();
    media::collect_files_pub(dir, &mut files, 0);
    files
        .into_iter()
        .filter(|(_, p)| {
            let name = p
                .file_name()
                .map(|n| n.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            if let Some(bad) = exclude_suffix {
                if name.ends_with(&bad.to_lowercase()) {
                    return false;
                }
            }
            p.extension()
                .map(|e| {
                    let e = e.to_string_lossy().to_lowercase();
                    exts.iter().any(|x| *x == e)
                })
                .unwrap_or(false)
        })
        .map(|(s, _)| s as i64)
        .collect()
}

/// 全账号扫描：一次建立磁盘索引，再遍历所有会话表，O(n) 判断缺失。
/// 数据量小（实测 44 张消息表 / 497 条媒体消息 / 1577 条 resource），毫秒级完成。
pub fn scan_all_missing(dbp: &Path, dec: &Path) -> Result<AllMissingSummary, String> {
    let sessions = db::list_sessions(dec).map_err(|e| e.to_string())?;
    // 按 (local_id, type) 精确索引 resource size
    let res_by_type = load_resource_sizes_by_type(dec);

    let acc = dbp.parent().ok_or("找不到账号目录")?;
    let video_mp4 = sizes_by_ext(&acc.join("msg").join("video"), &["mp4"]);
    let video_jpg = sizes_by_ext(&acc.join("msg").join("video"), &["jpg", "png"]);
    let attach_origin =
        sizes_by_ext_excluding(&acc.join("msg").join("attach"), &["dat"], Some("_t.dat"));
    let attach_all = sizes_by_ext(&acc.join("msg").join("attach"), &["dat"]);
    let attach_thumb = attach_all
        .difference(&attach_origin)
        .copied()
        .collect::<HashSet<i64>>();

    // 消息表可能分散在 message_0 / message_1 …：建「表名 → 所在分库」索引
    let mut existing: std::collections::HashMap<String, std::path::PathBuf> = Default::default();
    for p in db::message_dbs(dec) {
        let Ok(con) = rusqlite::Connection::open(&p) else {
            continue;
        };
        let names: Vec<String> = {
            let mut v = Vec::new();
            if let Ok(mut st) =
                con.prepare("SELECT name FROM sqlite_master WHERE type='table' AND name LIKE 'Msg_%'")
            {
                if let Ok(rows) = st.query_map([], |r| r.get::<_, String>(0)) {
                    v.extend(rows.flatten());
                }
            }
            v
        };
        for n in names {
            existing.entry(n).or_insert_with(|| p.clone());
        }
    }

    let mut per_session: Vec<SessionMissing> = Vec::new();
    let mut total_images_missing = 0usize;
    let mut total_videos_missing = 0usize;
    let mut total_bytes = 0u64;
    let scanned = sessions.len();

    for s in &sessions {
        let tab = {
            use md5::{Digest, Md5};
            format!("Msg_{:x}", Md5::digest(s.id.as_bytes()))
        };
        let Some(db_path) = existing.get(&tab) else {
            continue;
        };
        let Ok(con) = rusqlite::Connection::open(db_path) else {
            continue;
        };
        // 多取 message_content：只对确认缺失的消息才解压取 XML length，成本可控
        // 该会话的 chat_id（resource 查询必须用它隔离）
        let Some(chat_id) = media::chat_id_of(dec, &s.id) else {
            continue;
        };
        let mut rows_data: Vec<(i64, i64, Option<Vec<u8>>)> = Vec::new();
        if let Ok(mut st) = con.prepare(&format!(
            "SELECT local_id, local_type, message_content FROM \"{tab}\" WHERE local_type IN (3, 43)"
        )) {
            if let Ok(rows) = st.query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Option<Vec<u8>>>(2).ok().flatten(),
                ))
            }) {
                rows_data.extend(rows.flatten());
            }
        }
        if rows_data.is_empty() {
            continue;
        }

        let mut items = Vec::new();
        let mut images_missing = 0usize;
        let mut videos_missing = 0usize;
        let mut bytes = 0u64;
        let mut videos_with_cover = 0usize;

        for (local_id, lt, content) in rows_data {
            let is_video = lt == 43;
            let (origin_type, thumb_type) = if is_video {
                (RESTYPE_VIDEO_ORIGIN, RESTYPE_VIDEO_THUMB)
            } else {
                (RESTYPE_IMG_ORIGIN, RESTYPE_IMG_THUMB)
            };
            // 必须按 type 取：origin 是本体，thumb 是封面/缩略图
            let origin_size = res_by_type.get(&(chat_id, local_id, origin_type)).copied();
            let thumb_size = res_by_type.get(&(chat_id, local_id, thumb_type)).copied();
            let (origin_bucket, thumb_bucket) = if is_video {
                (&video_mp4, &video_jpg)
            } else {
                (&attach_origin, &attach_thumb)
            };
            // 本体已下载 = origin 记录的 size 命中本地同类型文件
            let origin_ok = origin_size
                .map(|s| origin_bucket.contains(&s))
                .unwrap_or(false);
            if origin_ok {
                continue;
            }
            let has_thumb = thumb_size
                .map(|s| thumb_bucket.contains(&s))
                .unwrap_or(false);
            // 缺失时才解压 XML：微信在「本体未下」时不下发 origin resource 记录，
            // 但 XML 的 length 属性是本体的真实大小
            let shown_size = match origin_size {
                Some(s) if s > 0 => s as u64,
                _ => xml_length(&db::message_text_of(content.as_deref())),
            };
            if is_video {
                videos_missing += 1;
                if has_thumb {
                    videos_with_cover += 1;
                }
            } else {
                images_missing += 1;
            }
            bytes += shown_size;
            items.push(MissingItem {
                local_id,
                kind: if is_video {
                    "视频".into()
                } else {
                    "图片".into()
                },
                time: String::new(),
                sender: String::new(),
                size_hint: if shown_size > 0 {
                    human_size(shown_size)
                } else {
                    String::new()
                },
                size_bytes: shown_size,
                has_cover: has_thumb,
                only_thumb: has_thumb,
                detail: if is_video {
                    "视频".into()
                } else {
                    "图片".into()
                },
            });
        }

        if items.is_empty() {
            continue;
        }
        items.sort_by(|a, b| {
            a.only_thumb
                .cmp(&b.only_thumb)
                .then_with(|| b.size_bytes.cmp(&a.size_bytes))
        });
        total_images_missing += images_missing;
        total_videos_missing += videos_missing;
        total_bytes += bytes;
        let totally_missing = items.iter().filter(|i| !i.only_thumb).count();
        let thumb_only = items.len() - totally_missing;
        per_session.push(SessionMissing {
            session_id: s.id.clone(),
            session_name: s.name.clone(),
            kind: s.kind.clone(),
            images_missing,
            videos_missing,
            total_bytes: bytes,
            total_hint: human_size(bytes),
            videos_with_cover,
            totally_missing,
            thumb_only,
            items,
        });
    }

    // 有「完全缺失」的会话排最前（用户真看不到），再按体积降序。
    // 注意 sort_by 返回 Less = a 在前：a 无完全缺失 → false，b 有 → true，false.cmp(true) = Less，a 被推到后面。
    per_session.sort_by(|a, b| {
        (a.totally_missing == 0)
            .cmp(&(b.totally_missing == 0))
            .then_with(|| b.totally_missing.cmp(&a.totally_missing))
            .then_with(|| b.total_bytes.cmp(&a.total_bytes))
    });
    let with_missing = per_session.len();
    let total_totally_missing: usize = per_session.iter().map(|s| s.totally_missing).sum();
    let total_thumb_only: usize = per_session.iter().map(|s| s.thumb_only).sum();
    Ok(AllMissingSummary {
        sessions_scanned: scanned,
        sessions_with_missing: with_missing,
        total_images_missing,
        total_videos_missing,
        total_totally_missing,
        total_thumb_only,
        total_bytes,
        total_hint: human_size(total_bytes),
        per_session,
    })
}

// ---------------- 新下载检测 ----------------

/// 快照：记录 (数据目录, 文件 size 集合)。
/// 带上目录是为了切换微信账号时自动重置基线，避免把另一账号的旧文件误报成「新增」。
static SNAPSHOT: std::sync::Mutex<Option<(String, HashSet<u64>)>> = std::sync::Mutex::new(None);

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NewMediaResult {
    pub scanned_files: usize,
    pub new_files: usize,
    /// 新增文件按 size 反查到的消息 local_id
    pub new_local_ids: Vec<i64>,
    pub details: Vec<String>,
}

/// 扫描 msg/video 目录，与上次快照比对，返回新增的 mp4 及其对应消息。
/// 首次调用只建基线（new_files = 0）。
pub fn check_new_media(dbp: &Path, dec: &Path) -> NewMediaResult {
    let vdir = match dbp.parent() {
        Some(p) => p.join("msg").join("video"),
        None => {
            return NewMediaResult {
                scanned_files: 0,
                new_files: 0,
                new_local_ids: Vec::new(),
                details: vec!["找不到微信数据目录".into()],
            }
        }
    };
    let mut files: Vec<(u64, PathBuf)> = Vec::new();
    media::collect_files_pub(&vdir, &mut files, 0);
    let now: HashSet<u64> = files
        .iter()
        .filter(|(_, p)| is_mp4(p))
        .map(|(s, _)| *s)
        .collect();

    let acc_key = dbp.to_string_lossy().to_string();
    let (new_files, added): (usize, Vec<u64>) = {
        let mut guard = match SNAPSHOT.lock() {
            Ok(g) => g,
            Err(_) => {
                return NewMediaResult {
                    scanned_files: now.len(),
                    new_files: 0,
                    new_local_ids: Vec::new(),
                    details: vec!["快照锁异常".into()],
                }
            }
        };
        match guard.as_ref() {
            // 换了账号：重置基线，不报新增
            Some((prev_key, _)) if prev_key != &acc_key => {
                let n = now.len();
                *guard = Some((acc_key.clone(), now.clone()));
                return NewMediaResult {
                    scanned_files: n,
                    new_files: 0,
                    new_local_ids: Vec::new(),
                    details: vec!["账号已切换，重建基线".into()],
                };
            }
            None => {
                let n = now.len();
                *guard = Some((acc_key.clone(), now.clone()));
                return NewMediaResult {
                    scanned_files: n,
                    new_files: 0,
                    new_local_ids: Vec::new(),
                    details: vec![format!("已建立基线：{n} 个视频文件")],
                };
            }
            Some((_, prev)) => {
                let added: Vec<u64> = now.difference(prev).copied().collect();
                *guard = Some((acc_key.clone(), now.clone()));
                (added.len(), added)
            }
        }
    };

    let mut new_local_ids: Vec<i64> = Vec::new();
    if !added.is_empty() {
        if let Ok(con) = rusqlite::Connection::open(dec.join("message").join("message_resource.db"))
        {
            if let Ok(mut st) = con.prepare(
                "SELECT DISTINCT i.message_local_id FROM MessageResourceDetail d
                 JOIN MessageResourceInfo i ON d.message_id = i.message_id
                 WHERE d.size = ?1",
            ) {
                for sz in &added {
                    if let Ok(it) = st.query_map([*sz as i64], |r| r.get::<_, i64>(0)) {
                        for lid in it.flatten() {
                            if !new_local_ids.contains(&lid) {
                                new_local_ids.push(lid);
                            }
                        }
                    }
                }
            }
        }
    }

    NewMediaResult {
        scanned_files: now.len(),
        new_files,
        new_local_ids,
        details: added
            .iter()
            .map(|s| format!("新视频 {}", human_size(*s)))
            .collect(),
    }
}
