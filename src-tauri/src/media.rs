// 微信 4.x 图片/视频 .dat 解密（V1 固定 key / V2 账号级 AES key + 单字节 XOR）
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use aes::cipher::{generic_array::GenericArray, BlockDecrypt, KeyInit};
use aes::{Aes128, Aes256};

use crate::wechat;

pub const V2_SIG: &[u8; 6] = b"\x07\x08V2\x08\x07";
pub const V1_SIG: &[u8; 6] = b"\x07\x08V1\x08\x07";
pub const V1_KEY: &[u8; 16] = b"cfcd208495d565ef";

fn is_v2(d: &[u8]) -> bool {
    d.len() >= 15 && &d[..6] == V2_SIG
}
fn is_v1(d: &[u8]) -> bool {
    d.len() >= 15 && &d[..6] == V1_SIG
}

/// 严格 magic（JPEG/PNG/GIF/WebP/wxgf），不接受 2 字节 BM，避免假阳性
fn magic_ok(b: &[u8]) -> bool {
    if b.len() < 12 {
        return false;
    }
    b.starts_with(&[0xFF, 0xD8, 0xFF])
        || b.starts_with(&[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A])
        || b.starts_with(b"GIF87a")
        || b.starts_with(b"GIF89a")
        || (b.starts_with(b"RIFF") && &b[8..12] == b"WEBP")
        || b.starts_with(b"wxgf")
}

fn aes_decrypt(seg: &[u8], key: &[u8; 16]) -> Vec<u8> {
    aes_decrypt_any(seg, key)
}

fn aes_decrypt_any(seg: &[u8], key: &[u8]) -> Vec<u8> {
    let n = seg.len() / 16 * 16;
    let mut out = seg[..n].to_vec();
    if key.len() == 16 {
        let cipher = Aes128::new(GenericArray::from_slice(key));
        for chunk in out.chunks_mut(16) {
            let block = GenericArray::from_mut_slice(chunk);
            cipher.decrypt_block(block);
        }
    } else if key.len() == 32 {
        let cipher = Aes256::new(GenericArray::from_slice(key));
        for chunk in out.chunks_mut(16) {
            let block = GenericArray::from_mut_slice(chunk);
            cipher.decrypt_block(block);
        }
    }
    out
}

/// V2 解密：AES 段（aligned，去 PKCS7）+ raw 段 + 单字节 XOR 段
/// XOR key 按 0x7C/0x88/0x0E/0x4A 试 + 末尾校验（PNG IEND / JPEG FF D9），兜底暴力 256
pub fn decrypt_v2(data: &[u8], key: &[u8; 16]) -> Option<Vec<u8>> {
    if !is_v2(data) {
        return None;
    }
    let aes_size = u32::from_le_bytes(data[6..10].try_into().ok()?) as usize;
    let xor_size = u32::from_le_bytes(data[10..14].try_into().ok()?) as usize;
    let align = (aes_size / 16 + 1) * 16;
    if 15 + align > data.len() {
        // 数据太短，按 aes_size 处理
        return None;
    }
    let seg = &data[15..15 + align];
    let mut dec = aes_decrypt(seg, key);
    // 去 PKCS7
    if let Some(&pad) = dec.last() {
        if (1..=16).contains(&pad) {
            let n = dec.len() - pad as usize;
            dec.truncate(n);
        }
    }
    let raw_start = 15 + align;
    let raw_end = data.len().saturating_sub(xor_size);
    let raw = if raw_end > raw_start {
        &data[raw_start..raw_end]
    } else {
        &[][..]
    };
    let mut body = dec;
    body.extend_from_slice(raw);
    let xseg = &data[raw_end..];

    if xseg.is_empty() {
        return Some(body);
    }
    let check_tail = |t: &[u8]| -> bool {
        t.len() >= 12
            && ((t.starts_with(&[0x89, 0x50]) && &t[t.len() - 8..] == b"IEND\xaeB`\x82")
                || (t.starts_with(&[0xFF, 0xD8]) && &t[t.len() - 2..] == b"\xff\xd9"))
    };
    // 常见 key 优先
    for k in [0x7Cu8, 0x5A, 0x88, 0x0E, 0x4A] {
        let mut test = body.clone();
        test.extend(xseg.iter().map(|b| b ^ k));
        if check_tail(&test) {
            return Some(test);
        }
    }
    // 暴力
    for k in 0..=255u8 {
        let mut test = body.clone();
        test.extend(xseg.iter().map(|b| b ^ k));
        if check_tail(&test) {
            return Some(test);
        }
    }
    // fallback：wxgf(HEVC) 等非图片格式尾部无法校验，用账号默认 XOR key
    body.extend(xseg.iter().map(|b| b ^ 0x7Cu8));
    Some(body)
}

pub fn decrypt_v1(data: &[u8]) -> Option<Vec<u8>> {
    if !is_v1(data) {
        return None;
    }
    let dec = aes_decrypt(&data[15..], V1_KEY);
    if magic_ok(&dec) {
        Some(dec)
    } else {
        None
    }
}

/// 尝试解密任意 .dat
pub fn decrypt_dat(data: &[u8], v2_key: Option<&[u8; 16]>) -> Option<Vec<u8>> {
    if let Some(k) = v2_key {
        if is_v2(data) {
            if let Some(d) = decrypt_v2(data, k) {
                if magic_ok(&d) {
                    return Some(d);
                }
            }
        }
    }
    if is_v1(data) {
        return decrypt_v1(data);
    }
    if magic_ok(data) {
        return Some(data.to_vec());
    }
    None
}

// ---------------- 样本与密钥搜索 ----------------

fn aes_seg_of(data: &[u8]) -> Option<Vec<u8>> {
    if !is_v2(data) {
        return None;
    }
    let aes_size = u32::from_le_bytes(data[6..10].try_into().ok()?) as usize;
    if aes_size < 16 || 15 + aes_size > data.len() {
        return None;
    }
    Some(data[15..15 + aes_size].to_vec())
}

/// 收集最多 n 个 V2 样本的 AES 段（不同会话优先）
pub fn pick_samples(db_storage: &Path, n: usize) -> Vec<Vec<u8>> {
    let base = match db_storage.parent() {
        Some(p) => p.join("msg").join("attach"),
        None => return Vec::new(),
    };
    let mut out: Vec<Vec<u8>> = Vec::new();
    collect(&base, 0, n, &mut out);
    out
}

fn collect(dir: &Path, depth: usize, n: usize, out: &mut Vec<Vec<u8>>) {
    if depth > 4 || out.len() >= n {
        return;
    }
    let rd = match std::fs::read_dir(dir) {
        Ok(r) => r,
        Err(_) => return,
    };
    for e in rd.flatten() {
        if out.len() >= n {
            return;
        }
        let p = e.path();
        if p.is_dir() {
            collect(&p, depth + 1, n, out);
        } else {
            let name = p
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default();
            if name.ends_with(".dat") && !name.ends_with("_t.dat") {
                if let Ok(d) = std::fs::read(&p) {
                    if let Some(seg) = aes_seg_of(&d) {
                        out.push(seg);
                    }
                }
            }
        }
    }
}

/// 轮询多进程内存找 V2 图片 AES key：
/// 候选 = alnum 段内 16 字节窗口；首块 AES 解密 magic 快筛；全段 + 多样本同时命中才认
///
/// 低特征版（2026-12-14）：只扫 MEM_PRIVATE 私有可写区、单区上限 16MB、按 (pid,base)
/// 去重避免反复撸同一块、每 10 轮才允许重扫一次、区间与轮询双重降频。
/// 目的：把「全地址空间高密度读取」收敛成「低频、限速、一次性内存读」，
/// 降低被微信反调试当作跨进程扫描上报的特征，同时保留「等 key 出现」的轮询能力。
pub fn find_key(pids: &[u32], samples: &[Vec<u8>], timeout_secs: u64) -> Option<[u8; 16]> {
    const MAX_REGION: usize = 16 * 1024 * 1024; // 单区上限：超大映射跳过
    const SCAN_INTERVAL: Duration = Duration::from_millis(600); // 轮询间隔（原 200ms）
    const REGION_SLEEP: Duration = Duration::from_millis(15); // 每读一块后小睡，降抖动
    const RESCAN_EVERY: u32 = 10; // 每 N 轮清空去重集合，允许重扫一次

    let segs: Vec<Vec<u8>> = samples.iter().take(3).cloned().collect();
    if segs.is_empty() {
        return None;
    }
    let first16 = &segs[0][..16];
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    let mut seen: HashSet<[u8; 32]> = HashSet::new();
    let mut seen_regions: HashSet<(u32, usize)> = HashSet::new();
    let mut round: u32 = 0;

    while Instant::now() < deadline {
        round = round.wrapping_add(1);
        if round % RESCAN_EVERY == 0 {
            seen_regions.clear(); // 定期允许重扫，兼顾 key 晚出现
        }
        for &pid in pids {
            for r in wechat::enum_regions(pid, true) {
                // 只读私有可写区里体量合理的块；跳过超大映射与已扫过的区
                if r.size == 0 || r.size > MAX_REGION {
                    continue;
                }
                if !seen_regions.insert((pid, r.base)) {
                    continue;
                }
                let d = match wechat::read_region_pub(pid, r.base, r.size) {
                    Some(d) => d,
                    None => continue,
                };
                let n = d.len();
                let mut i = 0usize;
                while i < n {
                    if d[i].is_ascii_graphic() || d[i] == b' ' {
                        let start = i;
                        while i < n && (d[i].is_ascii_graphic() || d[i] == b' ') {
                            i += 1;
                        }
                        let seg = &d[start..i];
                        for klen in [16usize, 32usize] {
                            if seg.len() < klen {
                                continue;
                            }
                            for w in seg.windows(klen) {
                                let mut key = [0u8; 32];
                                key[..klen].copy_from_slice(w);
                                let mut seen_key = [0u8; 32];
                                seen_key.copy_from_slice(&key);
                                if !seen.insert(seen_key) {
                                    continue;
                                }
                                let head = aes_decrypt_any(first16, &key[..klen]);
                                if !magic_ok(&head) {
                                    continue;
                                }
                                if segs
                                    .iter()
                                    .all(|s| magic_ok(&aes_decrypt_any(s, &key[..klen])))
                                {
                                    let mut out = [0u8; 16];
                                    out.copy_from_slice(&key[..16]);
                                    return Some(out);
                                }
                            }
                        }
                    } else {
                        i += 1;
                    }
                }
                std::thread::sleep(REGION_SLEEP);
            }
        }
        std::thread::sleep(SCAN_INTERVAL);
    }
    None
}

// ---------------- 媒体路径 ----------------

pub fn find_media_path(db_storage: &Path, session_id: &str, file_stem: &str) -> Option<PathBuf> {
    use md5::{Digest, Md5};
    let acc = db_storage.parent()?;
    let hash = format!("{:x}", Md5::digest(session_id.as_bytes()));
    let img_dir = acc.join("msg").join("attach").join(&hash);
    if !img_dir.exists() {
        return None;
    }
    fn walk(dir: &Path, stem: &str, depth: usize) -> Option<PathBuf> {
        if depth > 4 {
            return None;
        }
        for e in std::fs::read_dir(dir).ok()?.flatten() {
            let p = e.path();
            if p.is_dir() {
                if let Some(x) = walk(&p, stem, depth + 1) {
                    return Some(x);
                }
            } else {
                let n = p.file_name()?.to_string_lossy().to_string();
                if n == format!("{stem}.dat") || n == format!("{stem}_t.dat") {
                    return Some(p);
                }
            }
        }
        None
    }
    if let Some(x) = walk(&img_dir, file_stem, 0) {
        return Some(x);
    }
    // 兜底：全 attach 搜
    walk(&acc.join("msg").join("attach"), file_stem, 0)
}

/// 视频缩略图（msg/video/<date>/<md5>_thumb.jpg，明文）
pub fn find_video_thumb(db_storage: &Path, md5: &str) -> Option<PathBuf> {
    let acc = db_storage.parent()?;
    let vdir = acc.join("msg").join("video");
    let want = format!("{md5}_thumb.jpg");
    fn walk(dir: &Path, want: &str, depth: usize) -> Option<PathBuf> {
        if depth > 4 {
            return None;
        }
        for e in std::fs::read_dir(dir).ok()?.flatten() {
            let p = e.path();
            if p.is_dir() {
                if let Some(x) = walk(&p, want, depth + 1) {
                    return Some(x);
                }
            } else if p.file_name()?.to_string_lossy() == want {
                return Some(p);
            }
        }
        None
    }
    walk(&vdir, &want, 0)
}

/// 通过 message_resource.db 找某条消息的媒体文件：
/// MessageResourceInfo.message_local_id = local_id → message_id → MessageResourceDetail(size) → attach 内同大小 .dat
pub fn find_media_by_msg(
    db_storage: &Path,
    dec_dir: &Path,
    session_id: &str,
    local_id: i64,
    prefer_thumb: bool,
) -> Option<PathBuf> {
    use md5::{Digest, Md5};
    let res_db = dec_dir.join("message").join("message_resource.db");
    let con = rusqlite::Connection::open(&res_db).ok()?;
    let mut st = con
        .prepare(
            "SELECT d.size, d.type FROM MessageResourceDetail d
             JOIN MessageResourceInfo i ON d.message_id = i.message_id
             WHERE i.message_local_id = ?1
               AND d.type IN (262145, 131073, 65540, 3407875, 131074, 196610)",
        )
        .ok()?;
    let rows: Vec<(i64, i64)> = st
        .query_map([local_id], |r| Ok((r.get(0)?, r.get(1)?)))
        .ok()?
        .filter_map(|r| r.ok())
        .collect();
    if rows.is_empty() {
        return None;
    }
    // type: 0x20001(131073)=原图, 0x40001(262145)=缩略图
    let acc = db_storage.parent()?;
    let uh = {
        let mut h = Md5::new();
        h.update(session_id.as_bytes());
        format!("{:x}", h.finalize())
    };
    let base = acc.join("msg").join("attach").join(&uh);
    let mut files: Vec<(u64, PathBuf)> = Vec::new();
    collect_files(&base, &mut files, 0);

    let want_original = !prefer_thumb;
    // 1) 原图：type=131073/131074 的 size → 非 _t 文件
    if want_original {
        for (sz, ty) in &rows {
            if *ty != 131073 && *ty != 131074 && *ty != 196610 {
                continue;
            }
            for (fsz, p) in &files {
                if *fsz as i64 == *sz {
                    let name = p.file_name()?.to_string_lossy().to_string();
                    if !name.ends_with("_t.dat") {
                        return Some(p.clone());
                    }
                }
            }
        }
    }
    // 2) 缩略图：type=262145/65540 的 size → _t 文件
    for (sz, ty) in &rows {
        if *ty != 262145 && *ty != 65540 {
            continue;
        }
        for (fsz, p) in &files {
            if *fsz as i64 == *sz {
                let name = p.file_name()?.to_string_lossy().to_string();
                if name.ends_with("_t.dat") {
                    return Some(p.clone());
                }
            }
        }
    }
    // 3) 兜底：任意同 size
    for (sz, _) in &rows {
        for (fsz, p) in &files {
            if *fsz as i64 == *sz {
                return Some(p.clone());
            }
        }
    }
    None
}

pub fn collect_files_pub(dir: &Path, out: &mut Vec<(u64, PathBuf)>, depth: usize) {
    // 收所有文件（图片 .dat 和视频 .jpg/.mp4 都要）
    collect_any(dir, out, depth)
}

fn collect_any(dir: &Path, out: &mut Vec<(u64, PathBuf)>, depth: usize) {
    if depth > 4 {
        return;
    }
    let rd = match std::fs::read_dir(dir) {
        Ok(r) => r,
        Err(_) => return,
    };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            collect_any(&p, out, depth + 1);
        } else if let Ok(md) = std::fs::metadata(&p) {
            out.push((md.len(), p));
        }
    }
}

fn collect_files(dir: &Path, out: &mut Vec<(u64, PathBuf)>, depth: usize) {
    if depth > 4 {
        return;
    }
    let rd = match std::fs::read_dir(dir) {
        Ok(r) => r,
        Err(_) => return,
    };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            collect_files(&p, out, depth + 1);
        } else if p.extension().map(|x| x == "dat").unwrap_or(false) {
            if let Ok(md) = std::fs::metadata(&p) {
                out.push((md.len(), p));
            }
        }
    }
}

/// 旧版诊断命令只有文件名，聊天和提炼还会提供文件大小和时间。
pub fn find_file_by_name(db_storage: &Path, file_name: &str) -> Option<PathBuf> {
    find_attachment(db_storage, file_name, None, None)
}

pub fn find_attachment(
    db: &Path,
    name: &str,
    length: Option<u64>,
    ts: Option<i64>,
) -> Option<PathBuf> {
    let root = db.parent()?.join("msg/file");
    let name = name.trim();
    if name.is_empty() || name.contains(['/', '\\', ':']) {
        return None;
    }
    let target = Path::new(name);
    let stem = target.file_stem()?.to_str()?;
    let mut best = None;
    let mut ambiguous = false;
    let mut dirs = vec![(root.clone(), 0)];
    while let Some((dir, depth)) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() && depth < 4 {
                dirs.push((entry.path(), depth + 1));
            }
            if !kind.is_file() {
                continue;
            }
            let path = entry.path();
            let exact = entry.file_name().eq_ignore_ascii_case(name);
            if !exact {
                // 同名副本形如 index(1).html 或 index (2).html，不匹配 index.html.bak。
                if path.extension() != target.extension() {
                    continue;
                }
                let Some(suffix) = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .and_then(|s| s.strip_prefix(stem))
                else {
                    continue;
                };
                let number = suffix
                    .trim_start()
                    .strip_prefix('(')
                    .and_then(|s| s.strip_suffix(')'));
                if number.and_then(|s| s.parse::<u32>().ok()).is_none() {
                    continue;
                }
            }
            let Ok(info) = entry.metadata() else { continue };
            if length.is_some_and(|n| n > 0 && info.len() != n) {
                continue;
            }
            let distance = ts
                .filter(|&s| s > 0)
                .and_then(|s| {
                    let time = info
                        .modified()
                        .ok()?
                        .duration_since(std::time::UNIX_EPOCH)
                        .ok()?;
                    Some(time.as_secs().abs_diff(s as u64))
                })
                .unwrap_or(u64::MAX);
            let rank = (distance, !exact);
            match &best {
                Some((old, _)) if *old < rank => continue,
                Some((old, _)) if *old == rank => ambiguous = true,
                _ => {
                    best = Some((rank, path));
                    ambiguous = false;
                }
            }
        }
    }
    if ambiguous {
        return None;
    }
    let path = best?.1;
    path.canonicalize()
        .ok()?
        .starts_with(root.canonicalize().ok()?)
        .then_some(path)
}

/// 返回某条消息的全部候选媒体文件（按 size 匹配原图 / 高清 _h / 缩略图 _t）
pub fn find_media_all(
    db_storage: &Path,
    dec_dir: &Path,
    session_id: &str,
    local_id: i64,
) -> Vec<PathBuf> {
    use md5::{Digest, Md5};
    let res_db = dec_dir.join("message").join("message_resource.db");
    let con = match rusqlite::Connection::open(&res_db) {
        Ok(c) => c,
        Err(_) => return Vec::new(),
    };
    let chat_id = match chat_id_of(dec_dir, session_id) {
        Some(c) => c,
        None => return Vec::new(),
    };
    let sizes: Vec<i64> = match con
        .prepare(
            "SELECT d.size FROM MessageResourceDetail d
             JOIN MessageResourceInfo i ON d.message_id = i.message_id
             WHERE i.chat_id = ?1 AND i.message_local_id = ?2 AND d.size > 0",
        )
        .and_then(|mut st| {
            let v = st
                .query_map(rusqlite::params![chat_id, local_id], |r| r.get::<_, i64>(0))?
                .filter_map(|x| x.ok())
                .collect::<Vec<_>>();
            Ok(v)
        }) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    if sizes.is_empty() {
        return Vec::new();
    }
    let acc = match db_storage.parent() {
        Some(a) => a,
        None => return Vec::new(),
    };
    let uh = {
        let mut h = Md5::new();
        h.update(session_id.as_bytes());
        format!("{:x}", h.finalize())
    };
    let base = acc.join("msg").join("attach").join(&uh);
    let mut files: Vec<(u64, PathBuf)> = Vec::new();
    collect_files(&base, &mut files, 0);

    let mut out: Vec<PathBuf> = Vec::new();
    for sz in &sizes {
        for (fsz, p) in &files {
            if *fsz as i64 == *sz && !out.iter().any(|x| x == p) {
                out.push(p.clone());
            }
        }
    }
    out
}

// ---------------- wxgf（HEVC 裸流）转 JPEG ----------------

/// 找 ffmpeg：配置 > 常见路径 > PATH
pub fn find_ffmpeg() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("WECHAT_REFINERY_FFMPEG") {
        let pb = PathBuf::from(p);
        if pb.exists() {
            return Some(pb);
        }
    }
    // 常见安装位置；用户目录动态取，不写死用户名
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(home) = dirs::home_dir() {
        for rel in [
            "tools/ffmpeg/bin/ffmpeg.exe",
            "tools/ffmpeg-9.0.1-essentials_build/bin/ffmpeg.exe",
            "scoop/shims/ffmpeg.exe",
        ] {
            candidates.push(home.join(rel));
        }
    }
    candidates.push(PathBuf::from("C:/ffmpeg/bin/ffmpeg.exe"));
    candidates.push(PathBuf::from("C:/Program Files/ffmpeg/bin/ffmpeg.exe"));
    for pb in candidates {
        if pb.exists() {
            return Some(pb);
        }
    }
    // PATH 里找
    if let Ok(paths) = std::env::var("PATH") {
        for dir in paths.split(';') {
            let pb = PathBuf::from(dir).join("ffmpeg.exe");
            if pb.exists() {
                return Some(pb);
            }
        }
    }
    None
}

/// 把 wxgf 解出的 HEVC 裸流转成 JPEG（取最后一帧=成像帧）
/// 关键：跳过 wxgf 头里那个伪 NAL（00 00 00 01 04 00 00 00），从真正的 VPS 开始
pub fn wxgf_to_jpeg(hevc_payload: &[u8]) -> Option<Vec<u8>> {
    let ff = find_ffmpeg()?;
    // 找真正的 VPS（NAL type 32）
    let mut start = None;
    let mut i = 4usize;
    while i + 5 < hevc_payload.len() {
        if hevc_payload[i..i + 4] == [0, 0, 0, 1] {
            let t = (hevc_payload[i + 4] >> 1) & 0x3F;
            if t == 32 {
                start = Some(i);
                break;
            }
            i += 4;
        } else if hevc_payload[i..i + 3] == [0, 0, 1] {
            let t = (hevc_payload[i + 3] >> 1) & 0x3F;
            if t == 32 {
                start = Some(i);
                break;
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    let start = start.unwrap_or(0);
    let payload = &hevc_payload[start..];

    // 关键：临时文件名必须唯一（并发转码共用一个名字会互相覆盖）
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let stem = format!("wx_{}_{}_{seq}", std::process::id(), nanos);

    let tmp_dir = std::env::temp_dir().join("wechat-refinery-media");
    let _ = std::fs::create_dir_all(&tmp_dir);
    let hevc_path = tmp_dir.join(format!("{stem}.hevc"));
    let out_path = tmp_dir.join(format!("{stem}.jpg"));
    std::fs::write(&hevc_path, payload).ok()?;
    let status = crate::hidden_command(&ff)
        .args([
            "-y",
            "-f",
            "hevc",
            "-i",
            hevc_path.to_string_lossy().as_ref(),
            "-update",
            "1",
            "-q:v",
            "2",
            out_path.to_string_lossy().as_ref(),
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .ok()?;
    let data = if status.success() {
        std::fs::read(&out_path).ok()
    } else {
        None
    };
    let _ = std::fs::remove_file(&hevc_path);
    let _ = std::fs::remove_file(&out_path);
    data
}

/// 判断是否为缩略图文件
pub fn is_thumb(path: &Path) -> bool {
    path.file_name()
        .map(|n| n.to_string_lossy().ends_with("_t.dat"))
        .unwrap_or(false)
}

/// 只取原图候选（排除 _t.dat 缩略图）
pub fn find_media_originals(
    db_storage: &Path,
    dec_dir: &Path,
    session_id: &str,
    local_id: i64,
) -> Vec<PathBuf> {
    find_media_all(db_storage, dec_dir, session_id, local_id)
        .into_iter()
        .filter(|p| !is_thumb(p))
        .collect()
}

/// 找视频原文件：msg/video/<date>/<md5>.mp4（明文）
/// 按 message_resource 记录的**视频本体字节数**找本地 mp4。
/// `message_resource.db` 的 ChatName2Id 表：会话 username -> chat_id。
/// **必须用它限定 resource 查询**：`message_local_id` 是每个会话各自从 1 开始的，
/// 不同会话会有相同的 local_id（实测 lid=1 在 8+ 个会话里都存在），
/// 只按 local_id 查会串到别的会话，拿到完全错误的大小/type。
pub fn chat_id_of(dec_dir: &Path, session_id: &str) -> Option<i64> {
    let con =
        rusqlite::Connection::open(dec_dir.join("message").join("message_resource.db")).ok()?;
    con.query_row(
        "SELECT rowid FROM ChatName2Id WHERE user_name = ?1",
        [session_id],
        |r| r.get::<_, i64>(0),
    )
    .ok()
}

// local_id 只在会话内唯一。封面和视频分开匹配，避免把封面大小当作视频长度。
fn video_sizes(dec: &Path, session: &str, id: i64, ty: i64) -> Option<Vec<u64>> {
    let con = rusqlite::Connection::open_with_flags(
        dec.join("message").join("message_resource.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .ok()?;
    let mut q = con
        .prepare(
            "SELECT DISTINCT d.size FROM MessageResourceDetail d
         JOIN MessageResourceInfo i ON d.message_id = i.message_id
         JOIN ChatName2Id c ON c.rowid = i.chat_id
         WHERE c.user_name = ?1 AND i.message_local_id = ?2 AND d.type = ?3 AND d.size > 0
         ORDER BY d.size DESC",
        )
        .ok()?;
    let rows = q
        .query_map(rusqlite::params![session, id, ty], |row| {
            row.get::<_, u64>(0)
        })
        .ok()?;
    Some(rows.flatten().collect())
}

fn video_by_size(db: &Path, sizes: &[u64], ext: &str) -> Option<PathBuf> {
    if sizes.is_empty() {
        return None;
    }
    let mut files = Vec::new();
    collect_files_pub(&db.parent()?.join("msg").join("video"), &mut files, 0);
    for size in sizes {
        let mut hits = files.iter().filter(|(n, p)| {
            n == size && p.extension().is_some_and(|e| e.eq_ignore_ascii_case(ext))
        });
        if let Some((_, path)) = hits.next() {
            // 等长的不同视频不能靠扫描顺序决定，交给文件名匹配。
            if hits.next().is_none() {
                return Some(path.clone());
            }
        }
    }
    None
}

pub fn local_video(
    db: &Path,
    context: Option<(&Path, &str, i64)>,
    md5: Option<&str>,
    length: Option<u64>,
) -> Option<PathBuf> {
    let mut sizes = context
        .and_then(|(dir, sid, id)| video_sizes(dir, sid, id, 131074))
        .unwrap_or_default();
    if let Some(n) = length.filter(|&n| n > 0 && !sizes.contains(&n)) {
        sizes.push(n);
    }
    video_by_size(db, &sizes, "mp4").or_else(|| find_video_file(db, md5?))
}

pub fn video_cover(
    db: &Path,
    dec: &Path,
    sid: &str,
    id: i64,
    md5: Option<&str>,
) -> Option<Vec<u8>> {
    let path = video_sizes(dec, sid, id, 196610)
        .and_then(|sizes| video_by_size(db, &sizes, "jpg"))
        .or_else(|| find_video_thumb(db, md5?))?;
    std::fs::read(path)
        .ok()
        .filter(|data| data.starts_with(&[0xff, 0xd8, 0xff]))
}

pub fn is_media_attachment(ext: &str) -> bool {
    matches!(
        ext,
        "mp4"
            | "m4v"
            | "mov"
            | "webm"
            | "mp3"
            | "m4a"
            | "wav"
            | "ogg"
            | "flac"
            | "aac"
            | "jpg"
            | "jpeg"
            | "png"
            | "gif"
            | "webp"
            | "bmp"
            | "avif"
    )
}

pub fn find_video_file(db_storage: &Path, md5: &str) -> Option<PathBuf> {
    let acc = db_storage.parent()?;
    let vdir = acc.join("msg").join("video");
    let want = format!("{md5}.mp4");
    fn walk(dir: &Path, want: &str, depth: usize) -> Option<PathBuf> {
        if depth > 4 {
            return None;
        }
        for e in std::fs::read_dir(dir).ok()?.flatten() {
            let p = e.path();
            if p.is_dir() {
                if let Some(x) = walk(&p, want, depth + 1) {
                    return Some(x);
                }
            } else if p.file_name()?.to_string_lossy() == want {
                return Some(p);
            }
        }
        None
    }
    walk(&vdir, &want, 0)
}

pub use crate::preview::{
    preview_any_file, preview_office_file, preview_pdf_file, preview_text_file, preview_zip_file,
};

/// 从本地 mp4 抽一帧（ffmpeg）作为视觉分析输入
pub fn extract_video_frame(mp4: &Path) -> Option<Vec<u8>> {
    let ff = find_ffmpeg()?;
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp_dir = std::env::temp_dir().join("wechat-refinery-media");
    let _ = std::fs::create_dir_all(&tmp_dir);
    let out_path = tmp_dir.join(format!("vf_{}_{}_{seq}.jpg", std::process::id(), nanos));
    let status = crate::hidden_command(&ff)
        .args([
            "-y",
            "-ss",
            "1",
            "-i",
            &mp4.to_string_lossy(),
            "-frames:v",
            "1",
            "-update",
            "1",
            "-q:v",
            "3",
            "-vf",
            "scale='min(1280,iw)':-2",
            &out_path.to_string_lossy(),
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .ok()?;
    let data = if status.success() {
        std::fs::read(&out_path).ok()
    } else {
        None
    };
    let _ = std::fs::remove_file(&out_path);
    data.filter(|d| d.starts_with(&[0xFF, 0xD8, 0xFF]))
}

/// 抓取网页正文（去标签，取前 N 字符）
pub fn fetch_link_text(url: &str, max_chars: usize) -> Option<String> {
    fetch_link_text_with(url, max_chars, None)
}

/// 带 Cookie 的网页抓取（需登录的站点：用户在浏览器登录后复制 Cookie 即可）
pub fn fetch_link_text_with(url: &str, max_chars: usize, cookie: Option<&str>) -> Option<String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(12))
        .user_agent(
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 Chrome/120 Safari/537.36",
        )
        .build()
        .ok()?;
    let mut req = client.get(url);
    if let Some(c) = cookie {
        if !c.trim().is_empty() {
            req = req.header(reqwest::header::COOKIE, c.trim());
        }
    }
    let resp = req.send().ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let html = resp.text().ok()?;
    // 去 script/style
    let mut cleaned = String::with_capacity(html.len() / 2);
    let lower = html.to_lowercase();
    let mut i = 0usize;
    let bytes = html.as_bytes();
    while i < html.len() {
        if !html.is_char_boundary(i) {
            i += 1;
            continue;
        }
        if lower[i..].starts_with("<script") {
            if let Some(e) = lower[i..].find("</script>") {
                i += e + 9;
                continue;
            } else {
                break;
            }
        }
        if lower[i..].starts_with("<style") {
            if let Some(e) = lower[i..].find("</style>") {
                i += e + 8;
                continue;
            } else {
                break;
            }
        }
        if bytes[i] == b'<' {
            if let Some(e) = html[i..].find('>') {
                i += e + 1;
                cleaned.push(' ');
                continue;
            } else {
                break;
            }
        }
        // 逐字符拷贝（处理多字节）
        let ch_len = utf8_len(bytes[i]);
        let end = (i + ch_len).min(html.len());
        if let Some(ch) = html[i..end].chars().next() {
            cleaned.push(ch);
        }
        i = end;
    }
    let s = cleaned
        .replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
        .replace("&quot;", "\"");
    let collapsed: String = s
        .lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    if collapsed.trim().is_empty() {
        return None;
    }
    Some(collapsed.chars().take(max_chars).collect())
}

fn utf8_len(b: u8) -> usize {
    if b < 0x80 {
        1
    } else if b >> 5 == 0b110 {
        2
    } else if b >> 4 == 0b1110 {
        3
    } else if b >> 3 == 0b11110 {
        4
    } else {
        1
    }
}

/// 取一条图片消息的原图字节 + mime（供 AI 视觉分析）
pub fn image_bytes_for_msg(
    db_storage: &Path,
    dec_dir: &Path,
    session_id: &str,
    local_id: i64,
) -> Option<(Vec<u8>, String)> {
    let key_hex = crate::config::load_media_key(&db_storage.to_string_lossy());
    let key: Option<[u8; 16]> = key_hex.and_then(|h| hex::decode(h).ok()).and_then(|v| {
        if v.len() == 16 {
            let mut k = [0u8; 16];
            k.copy_from_slice(&v);
            Some(k)
        } else {
            None
        }
    });
    let mut candidates = find_media_originals(db_storage, dec_dir, session_id, local_id);
    if candidates.is_empty() {
        // 原图没下载：退回缩略图（_t.dat），AI 至少能看到大致画面
        candidates = find_media_all(db_storage, dec_dir, session_id, local_id)
            .into_iter()
            .filter(|p| is_thumb(p))
            .collect();
    }
    if candidates.is_empty() {
        return None;
    }
    candidates
        .sort_by_key(|p| std::cmp::Reverse(std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)));
    for path in &candidates {
        let data = match std::fs::read(path) {
            Ok(d) => d,
            Err(_) => continue,
        };
        let dec = match decrypt_dat(&data, key.as_ref()) {
            Some(d) => d,
            None => continue,
        };
        if dec.starts_with(&[0xFF, 0xD8, 0xFF]) {
            return Some((dec, "image/jpeg".into()));
        }
        if dec.starts_with(&[0x89, 0x50, 0x4E, 0x47]) {
            return Some((dec, "image/png".into()));
        }
        if dec.starts_with(b"GIF8") {
            return Some((dec, "image/gif".into()));
        }
        if dec.starts_with(b"RIFF") && dec.len() > 12 && &dec[8..12] == b"WEBP" {
            return Some((dec, "image/webp".into()));
        }
        if dec.starts_with(b"wxgf") {
            if let Some(jpg) = wxgf_to_jpeg(&dec) {
                return Some((jpg, "image/jpeg".into()));
            }
        }
    }
    None
}

// ---------------- 语音（SILK） ----------------

/// 从解密后的 media_0.db 提取某条语音的 SILK 原始字节
pub fn find_voice_data(dec_dir: &Path, session_id: &str, local_id: i64) -> Option<Vec<u8>> {
    let media_db = dec_dir.join("message").join("media_0.db");
    let con = rusqlite::Connection::open(&media_db).ok()?;
    // chat_name_id 是 Name2Id 的 rowid
    let chat_id: Option<i64> = con
        .query_row(
            "SELECT rowid FROM Name2Id WHERE user_name = ?1",
            [session_id],
            |r| r.get(0),
        )
        .ok();
    let chat_id = chat_id?;
    let data: Vec<u8> = con
        .query_row(
            "SELECT voice_data FROM VoiceInfo WHERE chat_name_id = ?1 AND local_id = ?2 LIMIT 1",
            rusqlite::params![chat_id, local_id],
            |r| r.get(0),
        )
        .ok()?;
    if data.is_empty() {
        None
    } else {
        Some(data)
    }
}

/// 把 SILK 存成文件并尝试转 WAV。
/// 优先用本机 Python + pilk（SILK_V3 解码器）；没有 Python 就只留 .silk
pub fn export_voice(silk: &[u8], cache_dir: &Path, stem: &str) -> Option<PathBuf> {
    let _ = std::fs::create_dir_all(cache_dir);
    let silk_path = cache_dir.join(format!("{stem}.silk"));
    std::fs::write(&silk_path, silk).ok()?;

    let wav_path = cache_dir.join(format!("{stem}.wav"));
    if wav_path.exists() {
        return Some(wav_path);
    }
    let pcm_path = cache_dir.join(format!("{stem}.pcm"));

    // 用 python + pilk 解 SILK → PCM，再手封 WAV
    let silk_arg = silk_path.to_string_lossy().replace('\\', "/");
    let pcm_arg = pcm_path.to_string_lossy().replace('\\', "/");
    let py_script = format!(
        "import pilk\npilk.decode(r'{}', r'{}', 24000)",
        silk_arg, pcm_arg
    );
    for py in ["python", "python3"] {
        let ok = crate::hidden_command(py)
            .args(["-c", &py_script])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ok {
            if let Ok(pcm) = std::fs::read(&pcm_path) {
                if !pcm.is_empty() {
                    let wav = pcm_to_wav(&pcm, 24000);
                    if std::fs::write(&wav_path, &wav).is_ok() {
                        let _ = std::fs::remove_file(&pcm_path);
                        return Some(wav_path);
                    }
                }
            }
            let _ = std::fs::remove_file(&pcm_path);
            break;
        }
    }

    // 兜底：ffmpeg（多数发行版不含 silk 解码器，静默失败）
    if let Some(ff) = find_ffmpeg() {
        let ok = crate::hidden_command(&ff)
            .args([
                "-y",
                "-f",
                "silk",
                "-i",
                silk_path.to_string_lossy().as_ref(),
                wav_path.to_string_lossy().as_ref(),
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ok && wav_path.exists() {
            return Some(wav_path);
        }
    }
    Some(silk_path)
}

/// PCM（s16le 24kHz 单声道）转 WAV 头
pub fn pcm_to_wav(pcm: &[u8], sample_rate: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(44 + pcm.len());
    let data_len = pcm.len() as u32;
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes()); // fmt chunk size
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&(sample_rate * 2).to_le_bytes()); // byte rate
    out.extend_from_slice(&2u16.to_le_bytes()); // block align
    out.extend_from_slice(&16u16.to_le_bytes()); // bits
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    out.extend_from_slice(pcm);
    out
}
