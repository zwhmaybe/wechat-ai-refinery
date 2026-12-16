// 微信路径识别 + 进程内存密钥扫描（Windows）
use std::collections::HashMap;
use std::ffi::c_void;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use anyhow::{anyhow, Result};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

// ---------------- 路径识别 ----------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Account {
    pub wxid: String,
    pub db_storage: String,
    pub root: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WechatRoot {
    pub path: String,
    pub accounts: Vec<Account>,
}

fn is_db_storage(p: &Path) -> bool {
    // 严格判据：两个关键库都在
    let strict = p.join("contact").join("contact.db").exists()
        && p.join("session").join("session.db").exists();
    if strict {
        return true;
    }
    // 宽松判据：目录名就是 db_storage，且至少有一个已知子库或 message 目录
    // 避免把任意同名目录误判：必须实际存在 contact/ session/ message/ 任一子目录下的 .db
    let named_ok = p
        .file_name()
        .map(|n| n.eq_ignore_ascii_case("db_storage"))
        .unwrap_or(false);
    if !named_ok {
        return false;
    }
    for sub in ["contact", "session", "message", "emoticon", "favorite", "sns", "head_image"] {
        let d = p.join(sub);
        if d.is_dir() {
            if let Ok(rd) = fs::read_dir(&d) {
                if rd.flatten().any(|e| {
                    e.path()
                        .extension()
                        .map(|x| x.eq_ignore_ascii_case("db"))
                        .unwrap_or(false)
                }) {
                    return true;
                }
            }
        }
    }
    false
}

fn push_unique(v: &mut Vec<PathBuf>, p: PathBuf) {
    if !v.iter().any(|x| x == &p) {
        v.push(p);
    }
}

/// 注册表里微信记录过的文件保存路径（4.x 主键是 HKCU\Software\Tencent\WeChat）
fn registry_save_paths() -> Vec<PathBuf> {
    use winreg::enums::KEY_READ;
    use winreg::RegKey;
    const KEYS: [&str; 2] = [r"Software\Tencent\WeChat", r"Software\Tencent\Weixin"];
    const VALUES: [&str; 3] = ["FileSavePath", "FileSavePathW", "SavePath"];
    let mut out = Vec::new();
    let hk = RegKey::predef(winreg::enums::HKEY_CURRENT_USER);
    for key in KEYS {
        let Ok(k) = hk.open_subkey_with_flags(key, KEY_READ) else {
            continue;
        };
        for value in VALUES {
            if let Ok(p) = k.get_value::<String, _>(value) {
                let p = p.trim().to_string();
                if !p.is_empty() {
                    out.push(PathBuf::from(p));
                }
            }
        }
    }
    out
}

/// 快速候选：注册表保存路径 + 上次使用的 db_storage 推导 + 常见目录
/// 全部命中即返回；都不存在才由 detect_roots 走全盘兜底扫描
fn quick_roots() -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = Vec::new();
    // 1) 注册表：FileSavePath 指向数据根（其下就是 xwechat_files）
    for save in registry_save_paths() {
        push_unique(&mut v, save.clone());
        push_unique(&mut v, save.join("xwechat_files"));
        if let Some(parent) = save.parent() {
            push_unique(&mut v, parent.join("xwechat_files"));
        }
    }
    // 2) 配置里上次用的 db_storage：<root>/<账号>/db_storage
    let cfg = crate::config::load();
    if !cfg.db_storage.is_empty() {
        let p = PathBuf::from(&cfg.db_storage);
        if let Some(root) = p.parent().and_then(|x| x.parent()) {
            push_unique(&mut v, root.to_path_buf());
        }
    }
    // 3) 系统文档目录（支持重定向）及常见默认目录
    if let Some(documents) = dirs::document_dir() {
        push_unique(&mut v, documents.join("xwechat_files"));
        push_unique(&mut v, documents.join("WeChat Files"));
    }
    if let Some(home) = dirs::home_dir() {
        for sub in ["Documents", ""] {
            for rel in ["xwechat_files", "WeChat Files"] {
                let mut p = home.clone();
                if !sub.is_empty() {
                    p.push(sub);
                }
                p.push(rel);
                push_unique(&mut v, p);
            }
        }
    }
    v
}

/// 全盘一级/二级目录兜底扫描（只在快速候选全部失效时调用）
fn scan_all_drives() -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = Vec::new();
    for d in b'C'..=b'Z' {
        let root = PathBuf::from(format!("{}:\\", d as char));
        if !root.exists() {
            continue;
        }
        v.push(root.join("xwechat_files"));
        if let Ok(rd) = fs::read_dir(&root) {
            let mut n = 0;
            for e in rd.flatten() {
                if n > 400 {
                    break;
                }
                n += 1;
                let p = e.path();
                if p.is_dir() {
                    v.push(p.join("xwechat_files"));
                    if let Ok(rd2) = fs::read_dir(&p) {
                        let mut m = 0;
                        for e2 in rd2.flatten() {
                            if m > 150 {
                                break;
                            }
                            m += 1;
                            let p2 = e2.path();
                            if p2.is_dir() {
                                v.push(p2.join("xwechat_files"));
                            }
                        }
                    }
                }
            }
        }
    }
    v
}

/// 全盘搜索真正的 db_storage 目录（不依赖父目录叫什么名字）。
/// 广度优先、深度限制、跳过系统目录，命中后反推存储根。
/// 这是「自动识别失败」时的最终手段：只要数据在盘上，就能找出来。
fn find_all_db_storage() -> Vec<PathBuf> {
    use std::collections::VecDeque;
    const MAX_DEPTH: usize = 4;
    const MAX_DIRS_PER_DRIVE: usize = 12000;
    // 系统/程序目录不进（保留 users，微信默认就在用户文档下）
    const SKIP: [&str; 12] = [
        "windows", "program files", "program files (x86)", "programdata",
        "$recycle.bin", "system volume information", "appdata", "node_modules",
        ".git", "target", "temp", "tmp",
    ];

    fn scan_drive(root: PathBuf) -> Vec<PathBuf> {
        let mut out: Vec<PathBuf> = Vec::new();
        let mut seen: std::collections::HashSet<String> = Default::default();
        let mut visited = 0usize;
        let mut q: VecDeque<(PathBuf, usize)> = VecDeque::new();
        q.push_back((root, 0));
        while let Some((dir, depth)) = q.pop_front() {
            if depth >= MAX_DEPTH || visited >= MAX_DIRS_PER_DRIVE {
                break;
            }
            let key = dir.to_string_lossy().to_string();
            if !seen.insert(key) {
                continue;
            }
            visited += 1;
            let Ok(rd) = fs::read_dir(&dir) else { continue };
            for e in rd.flatten() {
                let p = e.path();
                if !p.is_dir() {
                    continue;
                }
                let name = p.file_name().map(|x| x.to_string_lossy().to_string()).unwrap_or_default();
                let lower = name.to_lowercase();
                if lower == "db_storage" {
                    if is_db_storage(&p) {
                        if let Some(acct) = p.parent() {
                            if let Some(root2) = acct.parent() {
                                let rs = root2.to_string_lossy().to_string();
                                if !out.iter().any(|x| x.to_string_lossy() == rs) {
                                    out.push(root2.to_path_buf());
                                }
                            }
                        }
                    }
                    continue;
                }
                if SKIP.contains(&lower.as_str()) || name.starts_with('.') {
                    continue;
                }
                q.push_back((p, depth + 1));
            }
        }
        out
    }

    // 各盘并行扫（用户可能把微信放到 D:/E: 等）
    let drives: Vec<PathBuf> = (b'C'..=b'Z')
        .map(|d| PathBuf::from(format!("{}:\\", d as char)))
        .filter(|p| p.exists())
        .collect();
    let found: Vec<Vec<PathBuf>> = drives.into_par_iter().map(scan_drive).collect();
    let mut out: Vec<PathBuf> = Vec::new();
    for list in found {
        for r in list {
            if !out.iter().any(|x| x == &r) {
                out.push(r);
            }
        }
    }
    out
}

/// 接受存储父目录、xwechat_files、账号目录或 db_storage，统一成账号根目录。
pub fn normalize_storage_root(path: &Path) -> Option<PathBuf> {
    if !path.is_dir() {
        return None;
    }
    // 用户直接选中了 db_storage：往上两级是账号根目录
    if is_db_storage(path) {
        if let Some(acct) = path.parent() {
            if let Some(root) = acct.parent() {
                return Some(root.to_path_buf());
            }
        }
        return Some(path.to_path_buf());
    }
    // 用户选中了账号目录（其下就是 db_storage）
    if is_db_storage(&path.join("db_storage")) {
        return path.parent().map(Path::to_path_buf).or_else(|| Some(path.to_path_buf()));
    }
    // 用户选中了存储根目录（其下是 xwechat_files / WeChat Files / 直接账号目录）
    for candidate in [path.to_path_buf(), path.join("xwechat_files"), path.join("WeChat Files")] {
        if fs::read_dir(&candidate)
            .ok()
            .is_some_and(|entries| entries.flatten().any(|e| is_db_storage(&e.path().join("db_storage"))))
        {
            return Some(candidate);
        }
    }
    // 再宽一层：用户选中了 xwechat_files 的父目录，而其下还有一层嵌套
    if let Ok(rd) = fs::read_dir(path) {
        for e in rd.flatten() {
            let p = e.path();
            if !p.is_dir() {
                continue;
            }
            if is_db_storage(&p.join("db_storage")) {
                return Some(path.to_path_buf());
            }
            for inner in ["xwechat_files", "WeChat Files"] {
                let c = p.join(inner);
                if !c.is_dir() {
                    continue;
                }
                if fs::read_dir(&c)
                    .ok()
                    .is_some_and(|es| es.flatten().any(|x| is_db_storage(&x.path().join("db_storage"))))
                {
                    return Some(c);
                }
            }
        }
    }
    None
}

pub fn detect_roots() -> Vec<WechatRoot> {
    let cfg = crate::config::load();
    if !cfg.wechat_storage_path.is_empty() {
        return normalize_storage_root(Path::new(&cfg.wechat_storage_path))
            .map(|root| detect_roots_from(&[root]))
            .unwrap_or_default();
    }
    detect_system_roots()
}

pub fn detect_system_roots() -> Vec<WechatRoot> {
    let quick = detect_roots_from(&quick_roots());
    if !quick.is_empty() {
        return quick;
    }
    // 二级兜底：常见 xwechat_files 位置
    let mid = detect_roots_from(&scan_all_drives());
    if !mid.is_empty() {
        return mid;
    }
    // 最终兜底：直接全盘搜 db_storage 目录（不依赖父目录命名）
    let roots = find_all_db_storage();
    log::info!("detect_roots: 全盘搜 db_storage 命中 {} 个根：{:?}", roots.len(), roots);
    detect_roots_from(&roots)
}

/// 路径诊断：列出所有候选存储根、存在性、其下账号/db_storage 情况
/// 用于「找不到数据库目录」时定位真实数据在哪
pub fn diagnose_storage_paths() -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut seen: std::collections::HashSet<String> = Default::default();

    // 1) 注册表
    let reg = registry_save_paths();
    if reg.is_empty() {
        lines.push("[注册表] 未读取到 FileSavePath/SavePath（微信可能未登录过或从未改过存储位置）".into());
    } else {
        for p in &reg {
            lines.push(format!("[注册表] FileSavePath = {}", p.display()));
        }
    }

    // 2) 候选根逐个检查
    let mut candidates: Vec<PathBuf> = quick_roots();
    let all = scan_all_drives();
    for p in all.iter().take(200) {
        push_unique(&mut candidates, p.clone());
    }
    for root in candidates {
        let key = root.to_string_lossy().to_string();
        if !seen.insert(key.clone()) {
            continue;
        }
        if !root.exists() {
            continue;
        }
        let mut accts: Vec<String> = Vec::new();
        if let Ok(rd) = fs::read_dir(&root) {
            for e in rd.flatten().take(30) {
                let p = e.path();
                if !p.is_dir() {
                    continue;
                }
                let ds = p.join("db_storage");
                if ds.is_dir() {
                    let ok = is_db_storage(&ds);
                    let n_db = fs::read_dir(&ds)
                        .ok()
                        .map(|x| x.flatten().filter(|f| f.path().is_dir()).count())
                        .unwrap_or(0);
                    accts.push(format!(
                        "{}（db_storage {}，{} 个子目录）",
                        p.file_name().unwrap_or_default().to_string_lossy(),
                        if ok { "已识别" } else { "未通过判据" },
                        n_db
                    ));
                } else {
                    accts.push(format!(
                        "{}（无 db_storage）",
                        p.file_name().unwrap_or_default().to_string_lossy()
                    ));
                }
            }
        }
        if accts.is_empty() {
            lines.push(format!("[存在] {}（无子目录）", root.display()));
        } else {
            lines.push(format!("[存在] {} → {}", root.display(), accts.join("；")));
        }
    }
    // 3) 最终手段：全盘直接搜 db_storage 目录（不依赖父目录命名）
    let found = find_all_db_storage();
    if found.is_empty() {
        lines.push("[全盘搜索] 没找到任何有效的 db_storage 目录".into());
        lines.push("[结论] 本机上没有可识别的微信数据库目录，可能微信未登录过、数据在移动硬盘/网络盘，或存储路径异常".into());
        lines.push("[建议] 打开微信 → 设置 → 文件管理，查看「文件存储位置」；再在本页「选择文件夹」手动指过去".into());
    } else {
        for root in &found {
            let mut accts: Vec<String> = Vec::new();
            if let Ok(rd) = fs::read_dir(root) {
                for e in rd.flatten().take(30) {
                    let ds = e.path().join("db_storage");
                    if ds.is_dir() {
                        accts.push(format!(
                            "{}（db_storage {}）",
                            e.file_name().to_string_lossy(),
                            if is_db_storage(&ds) { "已识别" } else { "未通过判据" }
                        ));
                    }
                }
            }
            lines.push(format!(
                "[全盘搜索] 找到存储根 {} → {}",
                root.display(),
                if accts.is_empty() { "（无账号子目录）".to_string() } else { accts.join("；") }
            ));
        }
        lines.push("[建议] 把上面「找到存储根」的路径填进输入框，点「保存并识别」".into());
    }
    lines
}

#[cfg(test)]
mod storage_tests {
    use super::*;

    #[test]
    fn storage_inputs_resolve_to_the_same_root() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("xwechat_files");
        let account = root.join("account_1234");
        let db = account.join("db_storage");
        for rel in ["contact/contact.db", "session/session.db"] {
            let path = db.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, b"fixture").unwrap();
        }
        for path in [temp.path(), root.as_path(), account.as_path(), db.as_path()] {
            assert_eq!(normalize_storage_root(path), Some(root.clone()));
        }
        assert_eq!(normalize_storage_root(&temp.path().join("missing")), None);
        let empty = temp.path().join("empty");
        fs::create_dir(&empty).unwrap();
        assert_eq!(normalize_storage_root(&empty), None);
    }
}


fn detect_roots_from(candidates: &[PathBuf]) -> Vec<WechatRoot> {
    let mut out: Vec<WechatRoot> = Vec::new();
    let mut seen: std::collections::HashSet<String> = Default::default();
    for root in candidates {
        let root_s = root.to_string_lossy().to_string();
        if !root.exists() || seen.contains(&root_s) {
            continue;
        }
        seen.insert(root_s.clone());
        let mut accounts = Vec::new();
        if let Ok(rd) = fs::read_dir(root) {
            for e in rd.flatten() {
                let p = e.path();
                if !p.is_dir() {
                    continue;
                }
                let ds = p.join("db_storage");
                if is_db_storage(&ds) {
                    accounts.push(Account {
                        wxid: p
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .to_string(),
                        db_storage: ds.to_string_lossy().to_string(),
                        root: root_s.clone(),
                    });
                }
            }
        }
        if !accounts.is_empty() {
            out.push(WechatRoot {
                path: root_s,
                accounts,
            });
        }
    }
    out
}

// ---------------- 进程定位 ----------------

pub fn find_weixin_pid() -> Option<u32> {
    let mut sys = sysinfo::System::new_all();
    sys.refresh_all();
    sys.processes()
        .iter()
        .filter(|(_, p)| {
            p.name()
                .to_string_lossy()
                .eq_ignore_ascii_case("Weixin.exe")
        })
        .max_by_key(|(_, p)| p.memory())
        .map(|(pid, _)| pid.as_u32())
}

/// 查询占用指定文件的进程 pid 列表（Restart Manager）
#[cfg(windows)]
fn rstrm_pids(path: &Path) -> Vec<u32> {
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct ProcessInfo {
        pid: u32,
        started: [u32; 2],
        app_name: [u16; 256],
        service_name: [u16; 64],
        app_type: u32,
        status: u32,
        session_id: u32,
        restartable: i32,
    }
    #[link(name = "Rstrtmgr")]
    extern "system" {
        fn RmStartSession(handle: *mut u32, flags: u32, key: *mut u16) -> u32;
        fn RmRegisterResources(handle: u32, files: u32, names: *const *const u16,
            apps: u32, processes: *const c_void, services: u32, service_names: *const *const u16) -> u32;
        fn RmGetList(handle: u32, needed: *mut u32, count: *mut u32,
            info: *mut ProcessInfo, reasons: *mut u32) -> u32;
        fn RmEndSession(handle: u32) -> u32;
    }
    use std::os::windows::ffi::OsStrExt;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut out = Vec::new();
    unsafe {
        let mut handle = 0;
        let mut key = [0u16; 33];
        if RmStartSession(&mut handle, 0, key.as_mut_ptr()) != 0 {
            return out;
        }
        let name = wide.as_ptr();
        if RmRegisterResources(handle, 1, &name, 0, std::ptr::null(), 0, std::ptr::null()) == 0 {
            let mut needed = 0;
            let mut count = 0;
            let mut reasons = 0;
            let result = RmGetList(handle, &mut needed, &mut count, std::ptr::null_mut(), &mut reasons);
            if result == 234 && needed > 0 && needed < 4096 {
                let mut info: Vec<ProcessInfo> = vec![std::mem::zeroed(); needed as usize];
                count = needed;
                if RmGetList(handle, &mut needed, &mut count, info.as_mut_ptr(), &mut reasons) == 0 {
                    out = info.iter().take(count as usize).map(|p| p.pid).collect();
                }
            }
        }
        RmEndSession(handle);
    }
    out
}

/// 查询占用数据库的进程，与微信进程 PID 交叉验证，不把文件时间当登录凭据。
#[cfg(windows)]
fn wechat_owns_db(path: &Path, pids: &[u32]) -> bool {
    rstrm_pids(path).iter().any(|p| pids.contains(p))
}

/// 持有指定账号会话库（session.db）的进程 pid。
/// 微信 4.x 可能存在多个 Weixin.exe，扫描必须落在真正打开数据库的那个进程上。
pub fn db_owner_pids(db_storage: &Path) -> Vec<u32> {
    #[cfg(windows)]
    {
        let path = db_storage.join("session").join("session.db");
        if path.is_file() {
            return rstrm_pids(&path);
        }
        Vec::new()
    }
    #[cfg(not(windows))]
    {
        let _ = db_storage;
        Vec::new()
    }
}

pub fn detect_logged_in_account(db_storages: &[String]) -> Option<String> {
    let pids = find_weixin_pids();
    if pids.is_empty() {
        return None;
    }
    #[cfg(windows)]
    for db in db_storages {
        let path = Path::new(db).join("session").join("session.db");
        if path.is_file() && wechat_owns_db(&path, &pids) {
            log::debug!("检测到微信持有会话库：{db}");
            return Some(db.clone());
        }
    }
    None
}

/// 所有 Weixin.exe 进程（按内存降序）
pub fn find_weixin_pids() -> Vec<u32> {
    let mut sys = sysinfo::System::new_all();
    sys.refresh_all();
    let mut v: Vec<(u64, u32)> = sys
        .processes()
        .iter()
        .filter(|(_, p)| {
            p.name()
                .to_string_lossy()
                .eq_ignore_ascii_case("Weixin.exe")
        })
        .map(|(pid, p)| (p.memory(), pid.as_u32()))
        .collect();
    v.sort_by(|a, b| b.0.cmp(&a.0));
    v.into_iter().map(|(_, p)| p).collect()
}

/// 所有 Weixin.exe 进程：(pid, 内存字节, 启动时间 unix 秒)，按内存降序
pub fn weixin_processes() -> Vec<(u32, u64, u64)> {
    let mut sys = sysinfo::System::new_all();
    sys.refresh_all();
    let mut v: Vec<(u32, u64, u64)> = sys
        .processes()
        .iter()
        .filter(|(_, p)| {
            p.name()
                .to_string_lossy()
                .eq_ignore_ascii_case("Weixin.exe")
        })
        .map(|(pid, p)| (pid.as_u32(), p.memory(), p.start_time()))
        .collect();
    v.sort_by(|a, b| b.1.cmp(&a.1));
    v
}

/// 在进程所有可读内存里搜已知 32 字节 key 的明文（诊断用），返回首个命中地址
pub fn search_key_plain(pid: u32, key: &[u8]) -> Option<usize> {
    if key.len() != 32 {
        return None;
    }
    let regions = enum_regions(pid, false);
    for reg in &regions {
        let mut off = 0usize;
        while off < reg.size {
            let want = (reg.size - off).min(8 * 1024 * 1024);
            let read_len = (want + 31).min(reg.size - off);
            if let Some(data) = read_region(pid, reg.base + off, read_len) {
                let mut i = 0usize;
                while i + 32 <= data.len() {
                    if data[i] == key[0] && &data[i..i + 32] == key {
                        return Some(reg.base + off + i);
                    }
                    i += 1;
                }
            }
            off += want;
        }
    }
    None
}

/// 在进程内存里按任意字节串搜索（用于验证 key 的存储形式：raw / hex 字符串等）
pub fn search_bytes(pid: u32, needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > 4096 {
        return None;
    }
    let regions = enum_regions(pid, false);
    for reg in &regions {
        let mut off = 0usize;
        while off < reg.size {
            let want = (reg.size - off).min(8 * 1024 * 1024);
            let read_len = (want + needle.len() - 1).min(reg.size - off);
            if let Some(data) = read_region(pid, reg.base + off, read_len) {
                if data.len() >= needle.len() {
                    let mut i = 0usize;
                    while i + needle.len() <= data.len() {
                        if data[i] == needle[0] && &data[i..i + needle.len()] == needle {
                            return Some(reg.base + off + i);
                        }
                        i += 1;
                    }
                }
            }
            off += want;
        }
    }
    None
}

/// 从注册表取微信安装路径下的 Weixin.exe；配置里手动指定了安装目录时优先用配置。
pub fn weixin_exe_path() -> Option<PathBuf> {
    let cfg = crate::config::load();
    let manual = cfg.wechat_install_path.trim();
    if !manual.is_empty() {
        let mut p = PathBuf::from(manual);
        if !p.to_string_lossy().to_lowercase().ends_with("weixin.exe") {
            p.push("Weixin.exe");
        }
        if p.exists() {
            return Some(p);
        }
    }
    use winreg::enums::KEY_READ;
    use winreg::RegKey;
    let hk = RegKey::predef(winreg::enums::HKEY_CURRENT_USER);
    let k = hk
        .open_subkey_with_flags(r"Software\Tencent\Weixin", KEY_READ)
        .ok()?;
    let mut p: String = k.get_value("InstallPath").ok()?;
    if !p.to_lowercase().ends_with("weixin.exe") {
        p = format!("{}\\Weixin.exe", p.trim_end_matches('\\'));
    }
    let exe = PathBuf::from(p);
    if exe.exists() {
        Some(exe)
    } else {
        None
    }
}

/// 轮询扫描：微信刚启动的一段时间内密钥还在内存，多次扫直到抓齐或超时
///
/// 每轮限时 30 秒。原实现把剩余预算整段交给第一轮（step=32），大内存上
/// 第一轮吃光全部时间，step=8 回退轮永远跑不到——非 32 对齐的密钥就此漏掉。
pub fn poll_scan(pid: u32, sigs: &[DbSig], timeout_secs: u64) -> HashMap<String, String> {
    let start = std::time::Instant::now();
    let mut all: HashMap<String, String> = HashMap::new();
    let mut round = 0;
    while start.elapsed().as_secs() < timeout_secs {
        let remain: Vec<DbSig> = sigs
            .iter()
            .filter(|s| !all.contains_key(&s.rel))
            .cloned()
            .collect();
        if remain.is_empty() {
            break;
        }
        let left = timeout_secs.saturating_sub(start.elapsed().as_secs()).max(1);
        let budget = left.min(30);
        let step = if round % 2 == 0 { 32 } else { 8 };
        round += 1;
        let got = scan_keys(pid, &remain, step, true, budget, |_, _| {});
        all.extend(got);
        if all.len() >= sigs.len() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(1500));
    }
    all
}

// ---------------- 版本检测 ----------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VersionCheck {
    pub version: Option<String>,
    pub supported: bool,
    pub verified: bool,
    pub message: String,
    /// 支持版本的下载地址（仅 unsupported 时有值）
    pub download_url: Option<String>,
}

fn parse_ver(s: &str) -> Option<Vec<u32>> {
    let parts: Vec<&str> = s.split('.').collect();
    if parts.len() != 4 {
        return None;
    }
    let mut out = Vec::new();
    for p in parts {
        out.push(p.parse::<u32>().ok()?);
    }
    Some(out)
}

/// 从进程模块 Weixin.dll 的路径取当前运行版本（<安装目录>/<版本号>/Weixin.dll）
pub fn running_weixin_version() -> Option<String> {
    let pid = find_weixin_pid()?;
    #[link(name = "psapi")]
    extern "system" {
        fn EnumProcessModules(
            h: *mut c_void,
            lph_module: *mut *mut c_void,
            cb: u32,
            lpcb_needed: *mut u32,
        ) -> i32;
        fn GetModuleFileNameExW(
            h: *mut c_void,
            h_module: *mut c_void,
            name: *mut u16,
            size: u32,
        ) -> u32;
    }
    unsafe {
        let h = OpenProcess(ACCESS, 0, pid);
        if h.is_null() {
            return None;
        }
        let mut mods = vec![std::ptr::null_mut::<c_void>(); 1024];
        let mut needed = 0u32;
        let ok = EnumProcessModules(
            h,
            mods.as_mut_ptr(),
            (mods.len() * std::mem::size_of::<*mut c_void>()) as u32,
            &mut needed,
        );
        let mut version = None;
        if ok != 0 {
            let n = (needed as usize / std::mem::size_of::<*mut c_void>()).min(mods.len());
            for m in mods.iter().take(n) {
                let mut buf = [0u16; 1024];
                let len = GetModuleFileNameExW(h, *m, buf.as_mut_ptr(), buf.len() as u32);
                if len == 0 {
                    continue;
                }
                let path = String::from_utf16_lossy(&buf[..len as usize]);
                if path.to_lowercase().ends_with("weixin.dll") {
                    if let Some(parent) = Path::new(&path).parent() {
                        if let Some(name) = parent.file_name() {
                            let s = name.to_string_lossy().to_string();
                            if parse_ver(&s).is_some() {
                                version = Some(s);
                            }
                        }
                    }
                    break;
                }
            }
        }
        CloseHandle(h);
        version
    }
}

/// 回退：扫安装目录下的版本子目录，取最高版本
/// 微信安装目录（注册表 InstallPath 去掉 Weixin.exe）
pub fn weixin_install_dir() -> Option<PathBuf> {
    weixin_exe_path().and_then(|p| p.parent().map(|x| x.to_path_buf()))
}

pub fn installed_highest_version() -> Option<String> {
    installed_weixin_version()
}

fn installed_weixin_version() -> Option<String> {
    let exe = weixin_exe_path()?;
    let dir = exe.parent()?.to_path_buf();
    let mut best: Option<(Vec<u32>, String)> = None;
    if let Ok(rd) = fs::read_dir(&dir) {
        for e in rd.flatten() {
            let p = e.path();
            if !p.is_dir() {
                continue;
            }
            let name = p.file_name()?.to_string_lossy().to_string();
            if let Some(v) = parse_ver(&name) {
                if best.as_ref().map(|(b, _)| v > *b).unwrap_or(true) {
                    best = Some((v, name));
                }
            }
        }
    }
    best.map(|(_, n)| n)
}

/// 已验证可用的微信版本（4.2.1.52）
pub const SUPPORTED_VERSION: &str = "4.2.1.52";
/// 4.2.1.52 下载地址（腾讯官方 CDN 直链，升级渠道被锁后仍可手动下载）
/// 官方下载页（dldir1.qq.com 的直链在部分地区/CDN 节点不可达，统一指向官网下载页）
pub const SUPPORTED_DOWNLOAD_URL: &str = "https://pc.weixin.qq.com/";

/// 版本支持判定：4.0.x / 4.1.x / 4.2.x 支持；3.x 不支持；4.3+ 未验证；5.x+ 不支持
pub fn check_version() -> VersionCheck {
    let version = running_weixin_version().or_else(installed_weixin_version);
    let v = match version {
        Some(v) => v,
        None => {
            return VersionCheck {
                version: None,
                supported: true,
                verified: false,
                message: "未能识别微信版本（注册表/进程均不可读）。抓取前请确认微信已登录运行。"
                    .into(),
                download_url: None,
            }
        }
    };
    let parts = parse_ver(&v).unwrap_or_default();
    let major = *parts.first().unwrap_or(&0);
    let minor = *parts.get(1).unwrap_or(&0);
    if major == 4 && minor <= 2 {
        // 只有与实测基线完全一致的版本才标记「已验证」；
        // 同大版本的其他小版本（如 4.2.0.53）库结构/密钥机制可能不同，一律按未验证处理并给下载地址
        if v == SUPPORTED_VERSION {
            VersionCheck {
                version: Some(v.clone()),
                supported: true,
                verified: true,
                message: format!("微信 {v} 已验证支持"),
                download_url: None,
            }
        } else {
            VersionCheck {
                version: Some(v.clone()),
                supported: true,
                verified: false,
                message: format!(
                    "微信 {v} 未经验证：本程序实测基线是 {SUPPORTED_VERSION}。同大版本的其他小版本可能识别不到路径或抓不到密钥。

建议安装已验证版本 {SUPPORTED_VERSION}。"
                ),
                download_url: Some(SUPPORTED_DOWNLOAD_URL.to_string()),
            }
        }
    } else if major == 4 {
        VersionCheck {
            version: Some(v.clone()),
            supported: true,
            verified: false,
            message: format!(
                "微信 {v} 未经验证（支持范围 4.0~4.2.x），可能抓取失败。

建议安装已验证版本 {SUPPORTED_VERSION}。"
            ),
            download_url: Some(SUPPORTED_DOWNLOAD_URL.to_string()),
        }
    } else {
        VersionCheck {
            version: Some(v.clone()),
            supported: false,
            verified: false,
            message: format!(
                "微信 {v} 不在支持范围（仅支持 4.0~4.2.x）。

请安装已验证版本 {SUPPORTED_VERSION}。"
            ),
            download_url: Some(SUPPORTED_DOWNLOAD_URL.to_string()),
        }
    }
}

// ---------------- 内存枚举（raw FFI） ----------------

#[repr(C)]
struct MemoryBasicInformation {
    base_address: *mut c_void,
    allocation_base: *mut c_void,
    allocation_protect: u32,
    _pad: u32,
    region_size: usize,
    state: u32,
    protect: u32,
    ty: u32,
    _pad2: u32,
}

#[link(name = "kernel32")]
extern "system" {
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
    fn ReadProcessMemory(
        h: *mut c_void,
        addr: *const c_void,
        buf: *mut c_void,
        size: usize,
        read: *mut usize,
    ) -> i32;
    fn VirtualQueryEx(
        h: *mut c_void,
        addr: *const c_void,
        mbi: *mut MemoryBasicInformation,
        len: usize,
    ) -> usize;
    fn CloseHandle(h: *mut c_void) -> i32;
}

const ACCESS: u32 = 0x0400 | 0x0010; // QUERY_INFORMATION | VM_READ
const MEM_COMMIT: u32 = 0x1000;
const MEM_PRIVATE: u32 = 0x20000;

fn is_readable(protect: u32) -> bool {
    matches!(protect & 0xff, 0x02 | 0x04 | 0x08 | 0x20 | 0x40 | 0x80)
}

#[derive(Clone, Copy)]
pub struct Region {
    pub base: usize,
    pub size: usize,
}

pub fn enum_regions(pid: u32, private_only: bool) -> Vec<Region> {
    let mut out = Vec::new();
    unsafe {
        let h = OpenProcess(ACCESS, 0, pid);
        if h.is_null() {
            return out;
        }
        let mut addr: usize = 0;
        loop {
            let mut mbi: MemoryBasicInformation = std::mem::zeroed();
            let r = VirtualQueryEx(
                h,
                addr as *const c_void,
                &mut mbi,
                std::mem::size_of::<MemoryBasicInformation>(),
            );
            if r == 0 {
                break;
            }
            if mbi.state == MEM_COMMIT
                && is_readable(mbi.protect)
                && mbi.region_size > 0
                && mbi.region_size < 500 * 1024 * 1024
                && (!private_only || mbi.ty == MEM_PRIVATE)
            {
                out.push(Region {
                    base: mbi.base_address as usize,
                    size: mbi.region_size,
                });
            }
            let next = mbi.base_address as usize + mbi.region_size;
            if next <= addr {
                break;
            }
            addr = next;
        }
        CloseHandle(h);
    }
    out
}

pub fn read_region_pub(pid: u32, base: usize, size: usize) -> Option<Vec<u8>> {
    read_region(pid, base, size)
}

fn read_region(pid: u32, base: usize, size: usize) -> Option<Vec<u8>> {
    unsafe {
        let h = OpenProcess(ACCESS, 0, pid);
        if h.is_null() {
            return None;
        }
        let mut buf = vec![0u8; size];
        let mut read = 0usize;
        let ok = ReadProcessMemory(
            h,
            base as *const c_void,
            buf.as_mut_ptr() as *mut c_void,
            size,
            &mut read,
        );
        CloseHandle(h);
        if ok != 0 && read > 0 {
            buf.truncate(read);
            Some(buf)
        } else {
            None
        }
    }
}

// ---------------- 密钥验证 ----------------

#[derive(Debug, Clone)]
pub struct DbSig {
    pub rel: String,
    pub salt: [u8; 16],
    pub hdr: Vec<u8>,
    pub stored: [u8; 64],
    pub size: u64,
}

pub const PAGE: usize = 4096;
pub const SALT_SZ: usize = 16;
pub const RESERVE: usize = 80;
pub const HMAC_SZ: usize = 64;

pub fn build_sigs(db_storage: &Path) -> Result<Vec<DbSig>> {
    let mut out = Vec::new();
    walk_db(db_storage, db_storage, &mut out)?;
    if out.is_empty() {
        return Err(anyhow!("未找到数据库文件，请确认路径"));
    }
    Ok(out)
}

fn walk_db(base: &Path, dir: &Path, out: &mut Vec<DbSig>) -> Result<()> {
    for e in fs::read_dir(dir)? {
        let p = e?.path();
        if p.is_dir() {
            walk_db(base, &p, out)?;
            continue;
        }
        let name = p
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        if !name.ends_with(".db") || name.ends_with("-wal") || name.ends_with("-shm") {
            continue;
        }
        let meta = fs::metadata(&p)?;
        if meta.len() < PAGE as u64 {
            continue;
        }
        let mut head = vec![0u8; PAGE];
        use std::io::Read;
        let mut f = fs::File::open(&p)?;
        if f.read_exact(&mut head).is_err() {
            continue;
        }
        let mut salt = [0u8; 16];
        salt.copy_from_slice(&head[..SALT_SZ]);
        let hdr = head[SALT_SZ..PAGE - RESERVE + 16].to_vec();
        let mut stored = [0u8; 64];
        stored.copy_from_slice(&head[PAGE - HMAC_SZ..PAGE]);
        let rel = p
            .strip_prefix(base)
            .unwrap_or(&p)
            .to_string_lossy()
            .to_string();
        out.push(DbSig {
            rel,
            salt,
            hdr,
            stored,
            size: meta.len(),
        });
    }
    Ok(())
}

/// 库结构诊断（启动/加载时打进日志，用于远程判断版本差异）：
/// salt 是否明文 SQLite 头、文件是否 4096 对齐、HMAC 尾是否存在
pub fn structure_report(sigs: &[DbSig]) -> String {
    let mut parts = Vec::new();
    for sig in sigs.iter().take(3) {
        let plain = sig.salt.starts_with(b"SQLite format 3");
        let aligned = sig.size % 4096 == 0;
        parts.push(format!(
            "{} size={} aligned={} plain_sqlite={} salt={} tail={}",
            sig.rel,
            sig.size,
            aligned,
            plain,
            hex::encode(sig.salt),
            hex::encode(&sig.stored[..8])
        ));
    }
    parts.join(" | ")
}

pub fn verify_known(key: &[u8], sig: &DbSig) -> bool {
    verify(key, sig)
}

#[inline]
pub fn verify_bench(cand: &[u8], sigs: &[DbSig]) -> usize {
    let mut n = 0;
    for s in sigs {
        if verify(cand, s) {
            n += 1;
        }
    }
    n
}

#[inline]
pub fn plausible_key_pub(b: &[u8]) -> bool {
    plausible_key(b)
}

#[inline]
fn verify(cand: &[u8], sig: &DbSig) -> bool {
    use hmac::{Hmac, Mac};
    use sha2::Sha512;
    // 手写 PBKDF2-HMAC-SHA512, iter=2, dklen=32
    let mut mac_salt = sig.salt;
    for b in mac_salt.iter_mut() {
        *b ^= 0x3a;
    }
    let base = match Hmac::<Sha512>::new_from_slice(cand) {
        Ok(m) => m,
        Err(_) => return false,
    };
    let mut m1 = base.clone();
    m1.update(&mac_salt);
    m1.update(&[0u8, 0, 0, 1]);
    let u1 = m1.finalize().into_bytes();
    let mut m2 = base.clone();
    m2.update(&u1);
    let u2 = m2.finalize().into_bytes();
    let mut mac_key = [0u8; 32];
    for i in 0..32 {
        mac_key[i] = u1[i] ^ u2[i];
    }
    let mut mac = Hmac::<Sha512>::new_from_slice(&mac_key).unwrap();
    mac.update(&sig.hdr);
    mac.update(&[1u8, 0, 0, 0]);
    mac.finalize().into_bytes().as_slice() == &sig.stored[..]
}

/// 候选密钥的廉价预筛：32 字节随机 key 的去重字节数通常 ~30。
/// 结构化内存（指针/整数/ASCII）窗口去重字节数明显更低，先淘汰再算 4KB HMAC。
#[inline]
fn plausible_key(b: &[u8]) -> bool {
    // 两级廉价预筛（实测：真 32B 随机 key distinct>=28、单字节最大重复<=2）
    let mut masks = [0u64; 4];
    for &x in b {
        masks[(x >> 6) as usize] |= 1u64 << (x & 63);
    }
    let distinct: u32 = masks.iter().map(|m| m.count_ones()).sum();
    if distinct < 28 {
        return false;
    }
    // 单字节重复度：结构化数据常有 3 个以上同值字节
    let mut freq = [0u8; 256];
    let mut max_same = 0u8;
    for &x in b {
        let c = &mut freq[x as usize];
        *c = c.saturating_add(1);
        if *c > max_same {
            max_same = *c;
        }
    }
    max_same <= 4
}

#[inline]
fn chunk_is_zero(d: &[u8]) -> bool {
    let mut i = 0usize;
    while i + 8 <= d.len() {
        if u64::from_ne_bytes(d[i..i + 8].try_into().unwrap()) != 0 {
            return false;
        }
        i += 8;
    }
    d[i..].iter().all(|&b| b == 0)
}

/// 扫描进程内存，返回 db 相对路径 -> enc_key（带进度回调：done_bytes, total_bytes）
///
/// `budget_secs` > 0 时到点即停，已命中的密钥照常返回。
///
/// 注意：微信 4.x **每个库的 key 各不相同**（实测 4.2.1.52：20 库 20 把独立
/// 32 字节 key），必须对每个候选位置逐一验证所有未命中的库，不能只验一个库。
///
/// 性能：verify 是一次 4KB HMAC-SHA512，逐字节扫描 348MB 单核需要几十分钟。
/// 这里按 4MB 分块并行 + 32 字节去重字节数预筛，把无效候选挡在 HMAC 之前。
pub fn scan_keys<F>(
    pid: u32,
    sigs: &[DbSig],
    step: usize,
    private_only: bool,
    budget_secs: u64,
    progress: F,
) -> HashMap<String, String>
where
    F: Fn(usize, usize) + Sync + Send,
{
    const CHUNK: usize = 4 * 1024 * 1024;
    let t0 = std::time::Instant::now();
    let expired = || budget_secs > 0 && t0.elapsed().as_secs() >= budget_secs;
    let regions = enum_regions(pid, private_only);
    let total: usize = regions.iter().map(|r| r.size).sum();
    let found: Mutex<HashMap<String, String>> = Mutex::new(HashMap::new());
    let hit_flags: Vec<std::sync::atomic::AtomicBool> = (0..sigs.len())
        .map(|_| std::sync::atomic::AtomicBool::new(false))
        .collect();
    let cnt = AtomicUsize::new(0);
    let target = sigs.len();
    let done = AtomicUsize::new(0);
    let last_emit = AtomicUsize::new(0);
    let read_ok = AtomicUsize::new(0);
    let read_fail = AtomicUsize::new(0);

    // (起始地址, 本块字节数, 含 31 字节重叠的读取长度)
    let mut chunks: Vec<(usize, usize, usize)> = Vec::new();
    for r in &regions {
        let mut off = 0usize;
        while off < r.size {
            let want = (r.size - off).min(CHUNK);
            let read_len = (want + 31).min(r.size - off);
            chunks.push((r.base + off, want, read_len));
            off += want;
        }
    }

    let bump = |bytes: usize| {
        let d = done.fetch_add(bytes, Ordering::Relaxed) + bytes;
        if d - last_emit.load(Ordering::Relaxed) >= 32 * 1024 * 1024 {
            last_emit.store(d, Ordering::Relaxed);
            progress(d, total);
        }
    };

    chunks.par_iter().for_each(|&(addr, want, read_len)| {
        if cnt.load(Ordering::Relaxed) >= target {
            bump(want);
            return;
        }
        if expired() {
            bump(want);
            return;
        }
        let data = match read_region(pid, addr, read_len) {
            Some(d) => {
                read_ok.fetch_add(d.len(), Ordering::Relaxed);
                d
            }
            None => {
                read_fail.fetch_add(want, Ordering::Relaxed);
                bump(want);
                return;
            }
        };
        let n = data.len();
        if n < 32 || chunk_is_zero(&data) {
            bump(want);
            return;
        }
        let limit = want.min(n.saturating_sub(31));
        // 本 chunk 要验的库（快照，避免每候选原子读 20 次）
        let missing_local: Vec<&DbSig> = sigs
            .iter()
            .enumerate()
            .filter(|(i, _)| !hit_flags[*i].load(Ordering::Relaxed))
            .map(|(_, s)| s)
            .collect();
        if missing_local.is_empty() {
            bump(want);
            return;
        }
        let mut local: Vec<(String, String)> = Vec::new();
        let mut p = 0usize;
        while p < limit {
            if cnt.load(Ordering::Relaxed) >= target {
                break;
            }
            if p & 0xfff == 0 && expired() {
                break;
            }
            let cand = &data[p..p + 32];
            if plausible_key(cand) {
                // 用本 chunk 的库快照逐库验证（无原子操作）
                for sig in missing_local.iter() {
                    if verify(cand, sig) {
                        local.push((sig.rel.clone(), hex::encode(cand)));
                        hit_flags[sigs.iter().position(|x| x.rel == sig.rel).unwrap_or(0)]
                            .store(true, Ordering::Relaxed);
                        cnt.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            p += step;
        }
        if !local.is_empty() {
            let mut g = found.lock().unwrap();
            for (k, v) in local {
                g.insert(k, v);
            }
        }
        bump(want);
    });
    progress(total, total);
    let found = found.into_inner().unwrap();
    log::info!(
        "scan_keys: pid={pid} step={step} regions={} chunks={} total={}MB 读取成功={}MB 读取失败={}MB 命中={}/{} 耗时={:.1}s",
        regions.len(),
        chunks.len(),
        total / (1024 * 1024),
        read_ok.load(Ordering::Relaxed) / (1024 * 1024),
        read_fail.load(Ordering::Relaxed) / (1024 * 1024),
        found.len(),
        sigs.len(),
        t0.elapsed().as_secs_f32()
    );
    found
}
