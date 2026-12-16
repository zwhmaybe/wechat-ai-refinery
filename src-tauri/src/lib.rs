pub mod ai;
pub mod config;
pub mod crypto;
mod mcp;
mod original;
mod preview;
mod refine_ctx;

use refine_ctx::{gather_context, trunc_chars, MULTIMODAL_GUIDE};
pub mod db;
pub mod guard;
pub mod media;
pub mod media_pull;
pub mod wechat;
pub mod orders;
pub mod hook;
mod wechat_ui;

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use rayon::prelude::*;
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager};

/// 构造一个不弹控制台窗口的子进程（Windows 下加 CREATE_NO_WINDOW）。
/// 打包后的 exe 是 windows_subsystem="windows"，但 cmd/powershell/ffmpeg 这些
/// 控制台程序被 spawn 时仍会闪黑框，必须显式抑制。
pub fn hidden_command(program: impl AsRef<std::ffi::OsStr>) -> std::process::Command {
    let mut c = std::process::Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    c
}

#[derive(Serialize)]
pub struct ScanResult {
    pub total: usize,
    pub found: usize,
    pub missing: Vec<String>,
    pub keys: Vec<String>,
    pub out_dir: String,
    pub pid: Option<u32>,
}

#[tauri::command]
async fn detect_wechat() -> Vec<wechat::WechatRoot> {
    // 路径探测可能触发磁盘遍历，放到阻塞线程池，避免卡住其它 IPC
    let roots = tauri::async_runtime::spawn_blocking(wechat::detect_roots)
        .await
        .unwrap_or_default();
    let n: usize = roots.iter().map(|r| r.accounts.len()).sum();
    log::info!("detect_wechat: 找到 {} 个账号目录，根路径 {:?}", n, roots.iter().map(|r| &r.path).collect::<Vec<_>>());
    roots
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct WechatStoragePathInfo {
    configured_path: String,
    effective_path: String,
    is_manual: bool,
}

#[tauri::command]
async fn get_wechat_storage_path() -> WechatStoragePathInfo {
    let cfg = config::load();
    let configured = cfg.wechat_storage_path.trim().to_string();
    let effective = if !configured.is_empty() {
        wechat::normalize_storage_root(Path::new(&configured))
            .unwrap_or_else(|| PathBuf::from(&configured))
            .to_string_lossy()
            .to_string()
    } else {
        tauri::async_runtime::spawn_blocking(|| {
            wechat::detect_system_roots()
                .first()
                .map(|r| r.path.clone())
                .unwrap_or_default()
        })
        .await
        .unwrap_or_default()
    };
    WechatStoragePathInfo {
        configured_path: configured.clone(),
        effective_path: effective,
        is_manual: !configured.is_empty(),
    }
}

#[tauri::command]
fn set_wechat_storage_path(path: String) -> Result<String, String> {
    let path = path.trim();
    if path.is_empty() {
        return Err("路径为空".into());
    }
    let root = wechat::normalize_storage_root(Path::new(path))
        .ok_or_else(|| "该目录下未找到微信账号目录。请选择 xwechat_files（或其父目录 / 账号目录 / db_storage）。".to_string())?;
    let mut cfg = config::load();
    cfg.wechat_storage_path = root.to_string_lossy().to_string();
    config::save(&cfg).map_err(|e| e.to_string())?;
    log::info!("微信存储路径设为 {}", cfg.wechat_storage_path);
    Ok(cfg.wechat_storage_path)
}

#[tauri::command]
fn reset_wechat_storage_path() -> Result<(), String> {
    let mut cfg = config::load();
    cfg.wechat_storage_path.clear();
    config::save(&cfg).map_err(|e| e.to_string())?;
    log::info!("微信存储路径恢复为系统自动识别");
    Ok(())
}

#[tauri::command]
async fn detect_logged_in_account(db_storages: Vec<String>) -> Option<String> {
    tauri::async_runtime::spawn_blocking(move || wechat::detect_logged_in_account(&db_storages))
        .await
        .ok()
        .flatten()
}

#[tauri::command]
fn wechat_pid() -> Option<u32> {
    wechat::find_weixin_pid()
}

/// 启动时自动打开指定会话（名称包含匹配 / id 精确匹配）。
/// 用于自动化截图验证与脚本化打开：设置环境变量 WX_REFINERY_OPEN_SESSION 即可，不设则行为不变。
#[tauri::command]
fn open_session_hint() -> Option<String> {
    std::env::var("WX_REFINERY_OPEN_SESSION")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// 锁定微信版本：清理更新残留 + 禁用 WeixinUpdate.exe + 写版本基线。
/// 纯本地文件操作，不碰 hosts/网络，可逆（.disabled 改回原名即恢复）。
#[tauri::command]
async fn lock_version() -> Result<guard::VersionGuard, String> {
    tauri::async_runtime::spawn_blocking(guard::lock_version)
        .await
        .map_err(|e| e.to_string())?
}

/// 只检查版本是否被升级（启动时调用，不改任何东西）
#[tauri::command]
async fn check_version_guard() -> guard::VersionGuard {
    tauri::async_runtime::spawn_blocking(guard::check_version)
        .await
        .unwrap_or_else(|_| guard::VersionGuard {
            current: None,
            installed: Vec::new(),
            baseline: None,
            upgraded: false,
            cleaned: Vec::new(),
            updater_disabled: false,
        })
}

#[tauri::command]
fn check_wechat_version() -> wechat::VersionCheck {
    wechat::check_version()
}

// ---------------- 环境扫描（诊断：抓不到密钥时定位原因） ----------------

#[derive(Debug, Clone, Serialize)]
pub struct EnvCheck {
    pub label: String,
    /// ok | info | warn | fail
    pub status: String,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct EnvScanResult {
    pub checks: Vec<EnvCheck>,
    pub conclusion: String,
    pub hints: Vec<String>,
    /// 本次扫描抓到并已写入缓存的库数量
    pub captured: usize,
    /// 抓到的密钥明细（相对路径 -> 是否新写入）
    pub captured_dbs: Vec<String>,
    /// 扫描后缓存里可用的库总数
    pub cached_valid: usize,
    /// 库总数
    pub db_total: usize,
}

fn fmt_duration(secs: u64) -> String {
    if secs >= 3600 {
        format!("{} 小时 {} 分", secs / 3600, (secs % 3600) / 60)
    } else if secs >= 60 {
        format!("{} 分钟", secs / 60)
    } else {
        format!("{} 秒", secs)
    }
}

fn push_check(checks: &mut Vec<EnvCheck>, label: &str, status: &str, detail: String) {
    checks.push(EnvCheck {
        label: label.into(),
        status: status.into(),
        detail,
    });
}

#[tauri::command]
async fn env_scan(app: AppHandle, capture: Option<bool>) -> Result<EnvScanResult, String> {
    let cap = capture.unwrap_or(true);
    let a = app.clone();
    tauri::async_runtime::spawn_blocking(move || env_scan_inner(cap, Some(a)))
        .await
        .map_err(|e| e.to_string())
}

pub fn env_scan_inner(capture: bool, app: Option<AppHandle>) -> EnvScanResult {
    let mut checks: Vec<EnvCheck> = Vec::new();
    let mut hints: Vec<String> = Vec::new();
    let cfg = config::load();
    let db_storage = cfg.db_storage.clone();

    // 1) 微信进程
    let procs = wechat::weixin_processes();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let (main_pid, main_mem, main_start) = match procs.first() {
        Some(&(pid, mem, start)) => (pid, mem, start),
        None => {
            push_check(&mut checks, "微信进程", "fail", "未发现 Weixin.exe，微信未运行".into());
            return EnvScanResult {
                checks,
                conclusion: "微信未运行：打开微信并登录后再试".into(),
                hints: vec!["打开微信并登录，再点「加载」".into()],
                captured: 0, captured_dbs: Vec::new(), cached_valid: 0, db_total: 0,
            };
        }
    };
    let uptime = now.saturating_sub(main_start);
    push_check(
        &mut checks,
        "微信进程",
        if procs.len() > 1 { "info" } else { "ok" },
        format!(
            "{} 个 Weixin.exe 进程；主进程 pid={}，内存 {} MB，已运行 {}",
            procs.len(),
            main_pid,
            main_mem / 1048576,
            fmt_duration(uptime)
        ),
    );

    // 2) 微信版本
    let vc = wechat::check_version();
    let ver = vc.version.clone().unwrap_or_default();
    let version_ok = vc.supported;
    if !version_ok {
        push_check(&mut checks, "微信版本", "fail", format!("{ver} 不在支持范围（4.0~4.2.x）"));
        hints.push(format!(
            "安装已验证版本 {}：{}",
            wechat::SUPPORTED_VERSION,
            wechat::SUPPORTED_DOWNLOAD_URL
        ));
    } else if !ver.is_empty() && ver != wechat::SUPPORTED_VERSION {
        push_check(
            &mut checks,
            "微信版本",
            "warn",
            format!(
                "{ver} 在大版本范围内，但本程序实测基线是 {}。
路径结构、库格式、密钥机制都可能不同 → 识别不到路径或抓不到密钥多半是这个原因。",
                wechat::SUPPORTED_VERSION
            ),
        );
        hints.push(format!(
            "推荐版本 {}（本程序实测基线）。官方下载页：{}　官网只发布最新版，历史版本需自备安装包。",
            wechat::SUPPORTED_VERSION,
            wechat::SUPPORTED_DOWNLOAD_URL
        ));
        hints.push("若本机装过旧版本，微信会在安装目录下保留 <版本号> 子目录（如 4.2.1.52）；把注册表 HKCU\\Software\\Tencent\\Weixin 的 Version 指向对应版本可回退。".into());
        hints.push("换版本后请重新登录微信，再回本页点「扫描并抓取」".into());
    } else {
        push_check(&mut checks, "微信版本", "ok", format!("{ver}（已验证支持）"));
    }

    // 3) 数据库路径与结构
    if db_storage.is_empty() || !Path::new(&db_storage).is_dir() {
        // 把候选路径逐个摊开，让用户/远程支持一眼看出数据到底在哪
        let lines = wechat::diagnose_storage_paths();
        push_check(
            &mut checks,
            "数据库路径",
            "fail",
            format!("未识别到微信数据库路径
{}", lines.join("
")),
        );
        hints.push("先点下面的「浏览」选中 xwechat_files 下的账号目录（或它的上一级），再点「保存并识别」".into());
        hints.push("若上面列表里出现了含 db_storage 的路径，直接选它".into());
        return EnvScanResult {
            checks,
            conclusion: "未找到数据库目录：下面的候选路径里挑对的那个".into(),
            hints,
            captured: 0, captured_dbs: Vec::new(), cached_valid: 0, db_total: 0,
        };
    }
    let db_path = PathBuf::from(&db_storage);
    let sigs = match wechat::build_sigs(&db_path) {
        Ok(s) => s,
        Err(e) => {
            push_check(&mut checks, "数据库", "fail", format!("读取数据库失败：{e}"));
            return EnvScanResult {
                checks,
                conclusion: "数据库目录不可读".into(),
                hints,
                captured: 0, captured_dbs: Vec::new(), cached_valid: 0, db_total: 0,
            };
        }
    };
    let plain = sigs.iter().any(|s| s.salt.starts_with(b"SQLite format 3"));
    let unaligned = sigs.iter().filter(|s| s.size % 4096 != 0).count();
    push_check(
        &mut checks,
        "数据库",
        if plain { "fail" } else { "ok" },
        format!(
            "{} 个库；明文 SQLite: {}；非 4096 对齐: {}；结构: {}",
            sigs.len(),
            if plain { "是" } else { "否" },
            unaligned,
            wechat::structure_report(&sigs)
        ),
    );

    // 4) 会话库持有者（登录状态）
    let owners = wechat::db_owner_pids(&db_path);
    let logged_in = !owners.is_empty();
    push_check(
        &mut checks,
        "登录状态",
        if logged_in { "ok" } else { "fail" },
        if logged_in {
            format!("session.db 被进程持有：{:?}", owners)
        } else {
            "session.db 没有被任何进程持有——微信未登录或数据未加载".into()
        },
    );
    if !logged_in {
        hints.push("在手机上确认登录，等微信主界面加载完成后再点「加载」".into());
    }

    // 4.5) Hook 通道：已弃用（4.2.1.53 实测特征定位到的函数在登录窗口期也不被调用，抓不到 key）
    push_check(
        &mut checks,
        "Hook 通道",
        "info",
        "已弃用：实测该版本特征函数在登录时也不被调用，密钥只能靠内存扫描抓取".into(),
    );

    // 5) 密钥缓存
    let cached = config::load_keys(&db_storage);
    let mut valid_cached: Vec<Vec<u8>> = Vec::new();
    for sig in &sigs {
        if let Some(kh) = cached.get(&sig.rel) {
            if let Ok(kb) = hex::decode(kh) {
                if kb.len() == 32 && wechat::verify_known(&kb, sig) {
                    valid_cached.push(kb);
                }
            }
        }
    }
    let all_cached = !sigs.is_empty() && valid_cached.len() == sigs.len();
    push_check(
        &mut checks,
        "密钥缓存",
        if all_cached { "ok" } else if valid_cached.is_empty() { "warn" } else { "info" },
        format!(
            "缓存 {} 条，验证有效 {}/{}",
            cached.len(),
            valid_cached.len(),
            sigs.len()
        ),
    );

    // 6) 内存读取能力
    let regions = wechat::enum_regions(main_pid, false);
    let total: usize = regions.iter().map(|r| r.size).sum();
    let mut read_ok_bytes = 0usize;
    for reg in regions.iter().take(3) {
        if let Some(d) = wechat::read_region_pub(main_pid, reg.base, reg.size.min(1024 * 1024)) {
            read_ok_bytes += d.len();
        }
    }
    let can_read = total > 1024 * 1024 && read_ok_bytes > 0;
    push_check(
        &mut checks,
        "内存读取",
        if can_read { "ok" } else { "fail" },
        format!(
            "可读区域 {} 个，共 {} MB{}",
            regions.len(),
            total / 1048576,
            if can_read { "" } else { "；读取失败，请以管理员身份运行本程序" }
        ),
    );
    if !can_read {
        hints.push("右键本程序 →「以管理员身份运行」后重试".into());
    }

    // 6.5) 手动抓取并自动填充缓存：缺库时现场扫描，命中即写入 keys.json
    let mut captured: usize = 0;
    let mut captured_dbs: Vec<String> = Vec::new();
    if capture && can_read && logged_in && valid_cached.len() < sigs.len() {
        // 缺哪些库
        let missing: Vec<wechat::DbSig> = sigs
            .iter()
            .filter(|sg| {
                !cached.get(&sg.rel).and_then(|h| hex::decode(h).ok()).map(|kb| {
                    kb.len() == 32 && wechat::verify_known(&kb, sg)
                }).unwrap_or(false)
            })
            .cloned()
            .collect();
        if !missing.is_empty() {
            push_check(
                &mut checks,
                "自动抓取",
                "info",
                format!("缺 {} 个库的密钥，正在扫描内存（快扫 → 细扫 → 兜底）…", missing.len()),
            );
            let mut grabbed: std::collections::HashMap<String, String> = Default::default();
            let emit_env = |phase: &str, done: usize, total: usize, found: usize| {
                if let Some(a) = &app {
                    let _ = a.emit(
                        "env-scan-progress",
                        serde_json::json!({"phase":phase,"done":done,"total":total,"found":found}),
                    );
                }
            };
            // 快扫
            let a1 = app.clone();
            let fast = wechat::scan_keys(main_pid, &missing, 32, true, 45, |d, t| {
                if let Some(a) = &a1 {
                    let _ = a.emit("env-scan-progress",
                        serde_json::json!({"phase":"fast","done":d,"total":t,"found":0}));
                }
            });
            grabbed.extend(fast);
            emit_env("fast-done", 1, 1, grabbed.len());
            // 细扫缺的
            let rest: Vec<wechat::DbSig> = missing
                .iter()
                .filter(|sg| !grabbed.contains_key(&sg.rel))
                .cloned()
                .collect();
            if !rest.is_empty() {
                let a2 = app.clone();
                let fine = wechat::scan_keys(main_pid, &rest, 8, true, 60, |d, t| {
                    if let Some(a) = &a2 {
                        let _ = a.emit("env-scan-progress",
                            serde_json::json!({"phase":"full","done":d,"total":t,"found":0}));
                    }
                });
                grabbed.extend(fine);
                emit_env("fine-done", 1, 1, grabbed.len());
            }
            // 兜底：全区域
            let rest2: Vec<wechat::DbSig> = missing
                .iter()
                .filter(|sg| !grabbed.contains_key(&sg.rel))
                .cloned()
                .collect();
            if !rest2.is_empty() {
                let a3 = app.clone();
                let all = wechat::scan_keys(main_pid, &rest2, 16, false, 90, |d, t| {
                    if let Some(a) = &a3 {
                        let _ = a.emit("env-scan-progress",
                            serde_json::json!({"phase":"deep","done":d,"total":t,"found":0}));
                    }
                });
                grabbed.extend(all);
            }
            captured = grabbed.len();
            if captured > 0 {
                // 逐个再验证一次再落盘（防止实现变化引入脏数据）
                let mut clean: std::collections::HashMap<String, String> = Default::default();
                for (rel, hexkey) in grabbed.iter() {
                    if let Some(sg) = sigs.iter().find(|x| &x.rel == rel) {
                        if let Ok(kb) = hex::decode(hexkey) {
                            if kb.len() == 32 && wechat::verify_known(&kb, sg) {
                                clean.insert(rel.clone(), hexkey.clone());
                                captured_dbs.push(rel.clone());
                            }
                        }
                    }
                }
                if !clean.is_empty() {
                    config::save_keys(&db_storage, &clean);
                    valid_cached.extend(
                        clean
                            .iter()
                            .filter_map(|(_, h)| hex::decode(h).ok())
                            .filter(|kb| kb.len() == 32),
                    );
                    log::info!("env_scan: 抓到并写入缓存 {} 个库", clean.len());
                }
            }
            push_check(
                &mut checks,
                "自动抓取",
                if captured > 0 { "ok" } else { "warn" },
                if captured > 0 {
                    format!("抓到 {captured} 个库的密钥，已自动写入缓存（重启应用后仍可用）")
                } else {
                    "内存里没找到可用密钥：请在微信刚登录后的几分钟内重试".into()
                },
            );
            if captured == 0 {
                hints.push(
                    "关闭微信 → 重新打开 → 手机扫码登录 → 立刻回到本页点「开始扫描」，登录瞬间密钥还在内存里".into(),
                );
            }
        }
    }

    // 7) 内存中的 key 明文
    let mut key_in_mem = false;
    let mut scan_found = 0usize;
    if !valid_cached.is_empty() {
        key_in_mem = wechat::search_key_plain(main_pid, &valid_cached[0]).is_some();
        push_check(
            &mut checks,
            "密钥明文",
            if key_in_mem { "ok" } else { "warn" },
            if key_in_mem {
                "缓存中的 key 明文能在微信内存里搜到".into()
            } else {
                format!(
                    "缓存中 {} 把有效 key，但 key 明文不在内存——微信运行久了会被清理，属正常现象",
                    valid_cached.len()
                )
            },
        );
    } else if can_read && logged_in {
        let got = wechat::scan_keys(main_pid, &sigs, 32, true, 12, |_, _| {});
        scan_found = got.len();
        key_in_mem = scan_found > 0;
        push_check(
            &mut checks,
            "密钥明文",
            if key_in_mem { "ok" } else { "warn" },
            format!(
                "内存短扫描 12 秒（step=32）命中 {}/{} 个库的 key",
                scan_found,
                sigs.len()
            ),
        );
    }

    // 8) 结论
    let conclusion = if !version_ok {
        format!(
            "微信版本 {ver} 不在支持范围，请安装已验证版本 {}",
            wechat::SUPPORTED_VERSION
        )
    } else if !logged_in {
        "微信未登录或数据未加载：session.db 没有被任何进程持有。请在手机上确认登录后再试".into()
    } else if !can_read {
        "无法读取微信进程内存：权限不足，请以管理员身份运行本程序".into()
    } else if !valid_cached.is_empty() {
        if key_in_mem {
            "环境正常：已有可用密钥缓存，内存中也能搜到 key 明文".into()
        } else {
            format!(
                "已有 {} 把有效密钥缓存，直接点「加载」即可；要重新抓取 key 需：关闭微信 → 重新打开 → 登录 → 立刻点「加载」",
                valid_cached.len()
            )
        }
    } else if scan_found > 0 {
        format!("环境正常：内存中能扫到 {scan_found} 个库的 key，可以正常抓取")
    } else if uptime > 30 * 60 {
        format!(
            "微信已运行 {}，密钥已被清理出内存——这就是抓不到的原因。关闭微信 → 重新打开 → 登录 → 立刻点「开始扫描」",
            fmt_duration(uptime)
        )
    } else {
        format!(
            "微信运行 {} 但内存中没有 key 明文：可能是该版本（{ver}）密钥机制不同，或尚未完成登录",
            fmt_duration(uptime)
        )
    };

    EnvScanResult {
        checks,
        conclusion,
        hints,
        captured,
        captured_dbs,
        cached_valid: valid_cached.len(),
        db_total: sigs.len(),
    }
}

/// 存储路径诊断：返回候选路径与各自状态，供「找不到数据库」时定位
#[tauri::command]
fn diagnose_storage() -> Vec<String> {
    wechat::diagnose_storage_paths()
}

/// 密钥明细：每个库的缓存 key、是否通过 salt/HMAC 验证（供设置页直接查看）
#[derive(Serialize)]
pub struct KeyDetail {
    pub rel: String,
    pub key_hex: String,
    pub valid: bool,
}

#[tauri::command]
fn list_keys_detail() -> Vec<KeyDetail> {
    let cfg = config::load();
    let db_storage = cfg.db_storage.clone();
    if db_storage.is_empty() {
        return Vec::new();
    }
    let cached = config::load_keys(&db_storage);
    let sigs = wechat::build_sigs(std::path::Path::new(&db_storage)).unwrap_or_default();
    let mut out: Vec<KeyDetail> = Vec::new();
    // 先按已解密的库顺序输出
    for sig in &sigs {
        let key_hex = cached.get(&sig.rel).cloned().unwrap_or_default();
        let valid = !key_hex.is_empty()
            && hex::decode(&key_hex)
                .ok()
                .map(|kb| kb.len() == 32 && wechat::verify_known(&kb, sig))
                .unwrap_or(false);
        out.push(KeyDetail { rel: sig.rel.clone(), key_hex, valid });
    }
    // 缓存里多出来的（库已不存在）也列出来，便于排查
    for (rel, key_hex) in cached.iter() {
        if !sigs.iter().any(|s| &s.rel == rel) {
            out.push(KeyDetail { rel: rel.clone(), key_hex: key_hex.clone(), valid: false });
        }
    }
    out
}

// ---------------- 应用锁（PIN） ----------------

fn sha256_hex(s: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(s.as_bytes());
    hex::encode(h.finalize())
}

#[tauri::command]
fn lock_is_enabled() -> bool {
    let cfg = config::load();
    !cfg.lock_pin_hash.trim().is_empty()
}

#[tauri::command]
fn lock_set_pin(pin: String) -> Result<(), String> {
    let pin = pin.trim();
    if pin.len() < 4 {
        return Err("PIN 至少 4 位".into());
    }
    let mut salt = [0u8; 16];
    getrandom::fill(&mut salt).map_err(|_| "生成盐失败")?;
    let salt_hex = hex::encode(salt);
    let mut cfg = config::load();
    cfg.lock_pin_salt = salt_hex.clone();
    cfg.lock_pin_hash = sha256_hex(&format!("{salt_hex}:{pin}"));
    config::save(&cfg).map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
fn lock_clear_pin(pin: String) -> Result<(), String> {
    if !lock_verify_pin(pin)? {
        return Err("PIN 不正确".into());
    }
    let mut cfg = config::load();
    cfg.lock_pin_hash.clear();
    cfg.lock_pin_salt.clear();
    config::save(&cfg).map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
fn lock_verify_pin(pin: String) -> Result<bool, String> {
    let cfg = config::load();
    if cfg.lock_pin_hash.trim().is_empty() {
        return Ok(true);
    }
    let h = sha256_hex(&format!("{}:{}", cfg.lock_pin_salt, pin.trim()));
    use subtle::ConstantTimeEq;
    Ok(h.as_bytes().ct_eq(cfg.lock_pin_hash.as_bytes()).into())
}

// ---------------- 账号资料（昵称 / 微信号 / 头像） ----------------

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountBrief {
    pub wxid: String,
    pub db_storage: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountInfo {
    pub db_storage: String,
    pub nickname: Option<String>,
    pub alias: Option<String>,
    pub wxid: Option<String>,
    pub avatar: Option<String>,
    /// ready=本次读库成功 cached=来自本地缓存 pending=还没解析出来
    pub state: String,
    pub elapsed_ms: u64,
}

/// 同一次运行里避免多个账号解析请求同时扫内存
static ACCOUNT_SCAN_BUSY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn accounts_cache_file() -> PathBuf {
    config::config_dir().join("accounts_cache.json")
}

/// 缓存结构版本：解析规则变了就 +1，旧缓存自动作废（曾因排序规则错误缓存过旧联系人资料）
const ACCOUNTS_CACHE_VERSION: u32 = 2;

fn load_accounts_cache() -> HashMap<String, db::AccountProfile> {
    let v: serde_json::Value = std::fs::read_to_string(accounts_cache_file())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    if v.get("version").and_then(|x| x.as_u64()) != Some(ACCOUNTS_CACHE_VERSION as u64) {
        return HashMap::new();
    }
    v.get("accounts")
        .and_then(|x| serde_json::from_value(x.clone()).ok())
        .unwrap_or_default()
}

fn save_accounts_cache(m: &HashMap<String, db::AccountProfile>) {
    let p = accounts_cache_file();
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let doc = serde_json::json!({
        "version": ACCOUNTS_CACHE_VERSION,
        "accounts": m,
    });
    if let Ok(s) = serde_json::to_string_pretty(&doc) {
        let _ = std::fs::write(&p, s);
    }
}

/// 账号资料只需要这三个小库；路径分隔符跟随平台（keys.json 里 Windows 是反斜杠）
fn profile_rels() -> Vec<String> {
    [
        ("contact", "contact.db"),
        ("head_image", "head_image.db"),
        ("sns", "sns.db"),
    ]
    .iter()
    .map(|(d, f)| Path::new(d).join(f).to_string_lossy().to_string())
    .collect()
}

fn account_dir_name(db_storage: &Path) -> String {
    db_storage
        .parent()
        .and_then(|p| p.file_name())
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "default".into())
}

/// 已解密文件是否仍然新鲜（源库与 -wal 的修改时间都不晚于输出文件）
fn db_is_fresh(src: &Path, dst: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(dst) else {
        return false;
    };
    if meta.len() < 1024 {
        return false;
    }
    let Ok(dst_m) = meta.modified() else {
        return false;
    };
    let src_m = std::fs::metadata(src).and_then(|m| m.modified()).ok();
    let wal = PathBuf::from(format!("{}-wal", src.to_string_lossy()));
    let wal_m = std::fs::metadata(&wal).and_then(|m| m.modified()).ok();
    let newest = src_m.into_iter().chain(wal_m).max();
    match newest {
        Some(t) => dst_m >= t,
        None => true,
    }
}

/// 解密账号资料需要的小库（不要求全量库），返回 contact.db 是否可用
fn ensure_profile_dbs(db_storage: &Path, dec: &Path, keys: &HashMap<String, String>) -> bool {
    let mut contact_ok = false;
    for (i, rel) in profile_rels().iter().enumerate() {
        let src = db_storage.join(rel);
        if !src.exists() {
            continue;
        }
        let dst = dec.join(rel);
        let key = keys
            .get(rel)
            .and_then(|kh| hex::decode(kh).ok())
            .and_then(|kb| {
                if kb.len() == 32 {
                    let mut k = [0u8; 32];
                    k.copy_from_slice(&kb);
                    Some(k)
                } else {
                    None
                }
            });
        if !db_is_fresh(&src, &dst) {
            let Some(k) = key else { continue };
            if crypto::decrypt_db(&src, &dst, &k).is_err() {
                continue;
            }
        }
        // 增量总在变，已解密的库也合并一次 WAL（幂等覆盖）
        if let Some(k) = key {
            let _ = crypto::merge_wal(&src, &dst, &k);
        }
        if i == 0 && dst.exists() {
            contact_ok = true;
        }
    }
    contact_ok
}

fn resolve_account(
    a: &AccountBrief,
    cache: &HashMap<String, db::AccountProfile>,
    keys: Option<&HashMap<String, String>>,
) -> (AccountInfo, bool) {
    let db_storage = PathBuf::from(&a.db_storage);
    let name = account_dir_name(&db_storage);
    let dec = app_data_dir().join("decrypted").join(&name);
    let contact_dec = dec.join(Path::new("contact").join("contact.db"));

    let mut resolved = false;
    if contact_dec.exists() {
        resolved = true;
        // 有密钥时顺手补最三个小库的 WAL 增量
        if let Some(k) = keys {
            let _ = ensure_profile_dbs(&db_storage, &dec, k);
        }
    } else if let Some(k) = keys {
        resolved = ensure_profile_dbs(&db_storage, &dec, k);
    }

    if resolved {
        let prof = db::account_profile(&dec, &name);
        (
            AccountInfo {
                db_storage: a.db_storage.clone(),
                nickname: prof.nickname,
                alias: prof.alias,
                wxid: prof.wxid,
                avatar: prof.avatar,
                state: "ready".into(),
                elapsed_ms: 0,
            },
            true,
        )
    } else {
        let c = cache.get(&a.db_storage).cloned().unwrap_or_default();
        let has_cache = c.nickname.is_some() || c.alias.is_some() || c.avatar.is_some();
        (
            AccountInfo {
                db_storage: a.db_storage.clone(),
                nickname: c.nickname,
                alias: c.alias,
                wxid: c.wxid,
                avatar: c.avatar,
                state: if has_cache {
                    "cached".into()
                } else {
                    "pending".into()
                },
                elapsed_ms: 0,
            },
            false,
        )
    }
}

/// 账号资料解析：
/// - allow_scan=false：只读已解密库 / 本地缓存，毫秒级返回
/// - allow_scan=true：对还缺资料的账号，合并一次微信进程内存扫描（rayon 并行），补出密钥后读库
pub fn resolve_accounts(accounts: Vec<AccountBrief>, allow_scan: bool) -> Vec<AccountInfo> {
    let started = std::time::Instant::now();
    if accounts.is_empty() {
        return Vec::new();
    }
    let cache = load_accounts_cache();
    let keys_all: HashMap<String, HashMap<String, String>> = accounts
        .iter()
        .map(|a| (a.db_storage.clone(), config::load_keys(&a.db_storage)))
        .collect();

    // 阶段一：并行解析（已解密库 / 缓存密钥 / 本地资料缓存）
    let phase1: Vec<(AccountInfo, bool)> = accounts
        .par_iter()
        .map(|a| resolve_account(a, &cache, Some(&keys_all[&a.db_storage])))
        .collect();
    let pending_idx: Vec<usize> = phase1
        .iter()
        .enumerate()
        .filter(|(_, (_, ok))| !ok)
        .map(|(i, _)| i)
        .collect();
    let mut infos: Vec<AccountInfo> = phase1.into_iter().map(|(i, _)| i).collect();

    // 阶段二：内存扫描一次，覆盖全部缺资料的账号（微信正在运行才有）
    if allow_scan && !pending_idx.is_empty() {
        let already = ACCOUNT_SCAN_BUSY.swap(true, std::sync::atomic::Ordering::SeqCst);
        if !already {
            if let Some(pid) = wechat::find_weixin_pid() {
                let want = profile_rels();
                let mut tagged: Vec<wechat::DbSig> = Vec::new();
                for &i in &pending_idx {
                    let dbp = PathBuf::from(&accounts[i].db_storage);
                    if let Ok(sigs) = wechat::build_sigs(&dbp) {
                        for mut s in sigs {
                            if want.iter().any(|w| w == &s.rel) {
                                // rel 唯一化，扫描结果按前缀分发回各账号
                                s.rel = format!("{i}|{}", s.rel);
                                tagged.push(s);
                            }
                        }
                    }
                }
                if !tagged.is_empty() {
                    let mut got = wechat::scan_keys(pid, &tagged, 32, true, 20, |_, _| {});
                    let still: Vec<wechat::DbSig> = tagged
                        .iter()
                        .filter(|s| !got.contains_key(&s.rel))
                        .cloned()
                        .collect();
                    if !still.is_empty() {
                        got.extend(wechat::scan_keys(pid, &still, 8, true, 60, |_, _| {}));
                    }

                    let mut per: Vec<HashMap<String, String>> =
                        vec![HashMap::new(); accounts.len()];
                    for (k, v) in got {
                        if let Some((idx, real)) = k.split_once('|') {
                            if let Ok(i) = idx.parse::<usize>() {
                                if i < per.len() {
                                    per[i].insert(real.to_string(), v);
                                }
                            }
                        }
                    }
                    // 阶段三：并行解密 + 读资料
                    let updates: Vec<(usize, AccountInfo)> = pending_idx
                        .par_iter()
                        .map(|&i| {
                            let mut keys = keys_all[&accounts[i].db_storage].clone();
                            keys.extend(per[i].clone());
                            if !per[i].is_empty() {
                                config::save_keys(&accounts[i].db_storage, &keys);
                            }
                            let (info, _) = resolve_account(&accounts[i], &cache, Some(&keys));
                            (i, info)
                        })
                        .collect();
                    for (i, info) in updates {
                        infos[i] = info;
                    }
                }
            }
            ACCOUNT_SCAN_BUSY.store(false, std::sync::atomic::Ordering::SeqCst);
        }
    }

    // 缓存回写：有昵称/头像才写（避免把空结果覆盖成定局）
    let mut cache = cache;
    let mut dirty = false;
    for info in &infos {
        if info.state == "ready" && (info.nickname.is_some() || info.avatar.is_some()) {
            cache.insert(
                info.db_storage.clone(),
                db::AccountProfile {
                    nickname: info.nickname.clone(),
                    alias: info.alias.clone(),
                    wxid: info.wxid.clone(),
                    avatar: info.avatar.clone(),
                },
            );
            dirty = true;
        }
    }
    if dirty {
        save_accounts_cache(&cache);
    }

    let elapsed = started.elapsed().as_millis() as u64;
    for i in &mut infos {
        i.elapsed_ms = elapsed;
    }
    infos
}

#[tauri::command]
async fn account_infos(accounts: Vec<AccountBrief>, allow_scan: bool) -> Vec<AccountInfo> {
    tauri::async_runtime::spawn_blocking(move || resolve_accounts(accounts, allow_scan))
        .await
        .unwrap_or_default()
}

#[derive(Serialize)]
pub struct MediaKeyResult {
    pub found: bool,
    pub key: Option<String>,
}

/// 抓图片/视频解密密钥：需先在微信里打开 1~2 张图片
#[tauri::command]
async fn grab_media_key(db_storage: String, timeout_secs: u64) -> Result<MediaKeyResult, String> {
    let db_path = PathBuf::from(&db_storage);
    let samples = media::pick_samples(&db_path, 3);
    if samples.is_empty() {
        return Err("未找到 V2 图片样本（msg/attach 下没有 .dat）".into());
    }
    let pids = wechat::find_weixin_pids();
    if pids.is_empty() {
        return Err("微信未运行，请先打开微信".into());
    }
    let key = tauri::async_runtime::spawn_blocking(move || {
        media::find_key(&pids, &samples, timeout_secs)
    })
    .await
    .map_err(|e| e.to_string())?
    .ok_or("未找到图片密钥：在微信里打开任意一张图片即可自动获取")?;
    let kh = hex::encode(key);
    config::save_media_key(&db_storage, &kh);
    Ok(MediaKeyResult {
        found: true,
        key: Some(kh),
    })
}

/// 视频缩略图（明文 jpg）。优先按消息 local_id + resource size 找，回退 md5 文件名
#[tauri::command]
async fn get_video_thumb(
    db_storage: String,
    dec_dir: String,
    session_id: String,
    local_id: i64,
    md5: Option<String>,
) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || {
        use base64::Engine;
        let bytes = media::video_cover(
            Path::new(&db_storage),
            Path::new(&dec_dir),
            &session_id,
            local_id,
            md5.as_deref(),
        )
        .ok_or("本地没有视频封面")?;
        Ok(base64::engine::general_purpose::STANDARD.encode(bytes))
    })
    .await
    .map_err(|e| e.to_string())?
}

/// 取并解密一条媒体（图片），返回 base64。优先按消息 local_id 走 message_resource.db
#[tauri::command]
async fn get_media(
    db_storage: String,
    dec_dir: String,
    session_id: String,
    local_id: i64,
    file_stem: Option<String>,
) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || {
        get_media_sync(db_storage, dec_dir, session_id, local_id, file_stem)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// 明确选择「提炼内容」时，检查实际送入提炼的摘录。
#[tauri::command]
async fn preview_file_content(
    db_storage: String,
    file_name: String,
    media_length: Option<u64>,
    file_ts: Option<i64>,
) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let dbp = PathBuf::from(&db_storage);
        let p = media::find_attachment(&dbp, &file_name, media_length, file_ts)
            .ok_or("本地未找到匹配的文件")?;
        let text = media::preview_any_file(&p)
            .ok_or("未提取到可读正文，请检查文件格式、编码或是否加密。扫描件需要先识别文字。")?;
        Ok(refine_ctx::trunc_chars(&text, refine_ctx::MAX_FILE_CHARS))
    })
    .await
    .map_err(|e| e.to_string())?
}

/// 图片缩略图（原图没下载时退回微信 _t.dat 缩略图），勾选面板预览用
#[tauri::command]
async fn get_media_thumb(
    db_storage: String,
    dec_dir: String,
    session_id: String,
    local_id: i64,
) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let dbp = PathBuf::from(&db_storage);
        let dec = Path::new(&dec_dir);
        let (data, _mime) =
            media::image_bytes_for_msg(&dbp, dec, &session_id, local_id).ok_or("NO_THUMB")?;
        use base64::Engine;
        Ok::<_, String>(base64::engine::general_purpose::STANDARD.encode(&data))
    })
    .await
    .map_err(|e| e.to_string())?
}

fn get_media_sync(
    db_storage: String,
    dec_dir: String,
    session_id: String,
    local_id: i64,
    file_stem: Option<String>,
) -> Result<String, String> {
    let db_path = PathBuf::from(&db_storage);
    let dec = Path::new(&dec_dir);
    let key_hex = config::load_media_key(&db_storage);
    let key: Option<[u8; 16]> = key_hex.and_then(|h| hex::decode(h).ok()).and_then(|v| {
        if v.len() == 16 {
            let mut k = [0u8; 16];
            k.copy_from_slice(&v);
            Some(k)
        } else {
            None
        }
    });

    // 只要原图（排除 _t.dat 缩略图），大文件优先
    let mut candidates = media::find_media_originals(&db_path, dec, &session_id, local_id);
    if let Some(stem) = file_stem.as_deref() {
        for suffix in ["", "_h"] {
            let name = if suffix.is_empty() {
                stem.to_string()
            } else {
                format!("{stem}{suffix}")
            };
            if let Some(p) = media::find_media_path(&db_path, &session_id, &name) {
                if !media::is_thumb(&p) && !candidates.iter().any(|c| c == &p) {
                    candidates.push(p);
                }
            }
        }
    }
    if candidates.is_empty() {
        return Err("NO_ORIGINAL".into());
    }
    // 大文件优先（原图 > _h）
    candidates
        .sort_by_key(|p| std::cmp::Reverse(std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)));

    for path in &candidates {
        let data = match std::fs::read(path) {
            Ok(d) => d,
            Err(_) => continue,
        };
        let dec_bytes = match media::decrypt_dat(&data, key.as_ref()) {
            Some(d) => d,
            None => continue,
        };
        // 直接可渲染格式
        if dec_bytes.starts_with(&[0xFF, 0xD8, 0xFF])
            || dec_bytes.starts_with(&[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A])
            || dec_bytes.starts_with(b"GIF8")
            || (dec_bytes.starts_with(b"RIFF")
                && dec_bytes.len() > 12
                && &dec_bytes[8..12] == b"WEBP")
            || dec_bytes.starts_with(b"BM")
        {
            use base64::Engine;
            return Ok(base64::engine::general_purpose::STANDARD.encode(&dec_bytes));
        }
        // wxgf → ffmpeg 转 JPEG
        if dec_bytes.starts_with(b"wxgf") {
            if let Some(jpg) = media::wxgf_to_jpeg(&dec_bytes) {
                if jpg.starts_with(&[0xFF, 0xD8, 0xFF]) {
                    use base64::Engine;
                    return Ok(base64::engine::general_purpose::STANDARD.encode(&jpg));
                }
            }
        }
    }
    Err("CONVERT_FAILED".into())
}

fn voice_cache_stem(dec: &Path, session_id: &str, local_id: i64, silk: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    let identity = dec.canonicalize().unwrap_or_else(|_| dec.to_path_buf());
    hash.update(identity.to_string_lossy().as_bytes());
    hash.update([0]);
    hash.update(session_id.as_bytes());
    hash.update(local_id.to_le_bytes());
    hash.update(silk);
    hex::encode(hash.finalize())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TranscriptionProbe {
    supported: bool,
    provider: String,
    models: Vec<String>,
    message: String,
}

#[tauri::command]
async fn probe_transcription() -> TranscriptionProbe {
    let cfg = config::load();
    let Some(provider) = cfg.providers.iter()
        .find(|p| !cfg.transcription_provider.is_empty() && p.id == cfg.transcription_provider)
        .or_else(|| cfg.providers.iter().find(|p| p.id == cfg.active_provider))
        .or_else(|| cfg.providers.first())
    else {
        return TranscriptionProbe {
            supported: false,
            provider: String::new(),
            models: Vec::new(),
            message: "还没有配置供应商".into(),
        };
    };
    let name = provider.name.clone();
    if provider.protocol == "anthropic" {
        return TranscriptionProbe {
            supported: false, provider: name, models: Vec::new(),
            message: "Anthropic 协议不提供音频转写，请改用 OpenAI 兼容供应商".into(),
        };
    }
    match ai::audio_models(provider).await {
        Ok(models) if !models.is_empty() => TranscriptionProbe {
            supported: true,
            provider: name,
            message: format!("该供应商提供音频模型：{}", models.join("、")),
            models,
        },
        Ok(_) => TranscriptionProbe {
            supported: false,
            provider: name,
            models: Vec::new(),
            message: "该供应商的模型列表里没有音频模型，/audio/transcriptions 大概率不可用".into(),
        },
        Err(e) => TranscriptionProbe {
            supported: false,
            provider: name,
            models: Vec::new(),
            message: format!("探测失败：{e}"),
        },
    }
}

#[tauri::command]
async fn transcribe_voice(dec_dir: String, session_id: String, local_id: i64) -> Result<String, String> {
    let cfg = config::load();
    let provider = cfg.providers.iter()
        .find(|p| !cfg.transcription_provider.is_empty() && p.id == cfg.transcription_provider)
        .or_else(|| cfg.providers.iter().find(|p| p.id == cfg.active_provider))
        .or_else(|| cfg.providers.first())
        .cloned()
        .ok_or("请先在设置中添加支持音频转写的 AI 供应商")?;
    let model = cfg.transcription_model.clone();
    let dec = PathBuf::from(dec_dir);
    let voice_session = session_id.clone();
    let (text_path, cached, wav) = tauri::async_runtime::spawn_blocking(move || {
        let silk = media::find_voice_data(&dec, &session_id, local_id)
            .ok_or("本地无该语音数据（可能在手机端或已清理）")?;
        let stem = voice_cache_stem(&dec, &session_id, local_id, &silk);
        let cache = app_data_dir().join("voice");
        let text_path = cache.join(format!("{stem}.txt"));
        if let Ok(text) = std::fs::read_to_string(&text_path) {
            if !text.trim().is_empty() {
                return Ok((text_path, Some(text), Vec::new()));
            }
        }
        let path = media::export_voice(&silk, &cache, &stem)
            .filter(|p| p.extension().is_some_and(|ext| ext == "wav"))
            .ok_or("SILK 语音解码失败，请检查本机 Python pilk 或 ffmpeg")?;
        let wav = std::fs::read(path).map_err(|e| format!("读取语音失败：{e}"))?;
        if wav.len() > 25 * 1024 * 1024 {
            return Err("语音文件超过 25MB，请缩短音频后再转写".into());
        }
        Ok::<_, String>((text_path, None, wav))
    }).await.map_err(|e| e.to_string())??;
    if let Some(text) = cached { return Ok(text); }
    let result = ai::transcribe_voice(&provider, wav, &model)
        .await.map_err(|e| e.to_string())?;
    if let Some(parent) = text_path.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            log::warn!("语音转写结果目录创建失败：{e}");
        }
    }
    if let Err(e) = std::fs::write(&text_path, &result) {
        log::warn!("语音转写成功，但结果缓存写入失败：{e}");
    }
    log::info!("语音转文字完成：{voice_session} local_id={local_id}，{} 字", result.chars().count());
    Ok(result)
}

/// 提取语音，同时返回本机已缓存的转写结果。
#[tauri::command]
async fn get_voice(
    dec_dir: String,
    session_id: String,
    local_id: i64,
) -> Result<VoiceResult, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let dec = PathBuf::from(&dec_dir);
        let silk = media::find_voice_data(&dec, &session_id, local_id)
            .ok_or("本地无该语音数据（可能在手机端或已清理）")?;
        let cache = app_data_dir().join("voice");
        let stem = voice_cache_stem(&dec, &session_id, local_id, &silk);
        let path = media::export_voice(&silk, &cache, &stem);
        use base64::Engine;
        // 若转出 wav，把字节读出来给前端内嵌播放
        let wav_b64 = path
            .as_ref()
            .filter(|p| p.extension().map(|e| e == "wav").unwrap_or(false))
            .and_then(|p| std::fs::read(p).ok())
            .map(|b| base64::engine::general_purpose::STANDARD.encode(&b));
        Ok::<_, String>(VoiceResult {
            silk_b64: base64::engine::general_purpose::STANDARD.encode(&silk),
            silk_size: silk.len(),
            exported: path.map(|p| p.to_string_lossy().to_string()),
            wav_b64,
            transcript: std::fs::read_to_string(cache.join(format!("{stem}.txt"))).ok(),
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

#[derive(Serialize)]
pub struct VoiceResult {
    /// SILK 原始字节（浏览器不能直接播放，供导出）
    pub silk_b64: String,
    pub silk_size: usize,
    /// 已导出的本地路径（.silk 或 .wav）
    pub exported: Option<String>,
    /// 转出的 WAV 字节（base64，供 WebView 内嵌播放）
    pub wav_b64: Option<String>,
    pub transcript: Option<String>,
}

/// 只向播放器开放已匹配的单个文件，asset 协议支持 Range 拖动播放。
fn media_asset(app: &AppHandle, db: &Path, folder: &str, path: PathBuf) -> Result<String, String> {
    let root = db
        .parent()
        .ok_or("无效的本地目录")?
        .join("msg")
        .join(folder);
    let canonical = path.canonicalize().map_err(|_| "本地附件已移动或删除")?;
    if !canonical.is_file()
        || !canonical.starts_with(root.canonicalize().map_err(|_| "本地附件目录不存在")?)
    {
        return Err("文件不在本地附件目录中".into());
    }
    app.asset_protocol_scope()
        .allow_file(&path)
        .map_err(|e| e.to_string())?;
    Ok(path.to_string_lossy().into_owned())
}

#[tauri::command]
async fn get_video_asset(
    app: AppHandle,
    db_storage: String,
    dec_dir: Option<String>,
    session_id: Option<String>,
    local_id: Option<i64>,
    md5: Option<String>,
    media_length: Option<u64>,
) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let db = Path::new(&db_storage);
        let context = dec_dir
            .as_deref()
            .zip(session_id.as_deref())
            .zip(local_id)
            .map(|((dir, sid), lid)| (Path::new(dir), sid, lid));
        let path =
            media::local_video(db, context, md5.as_deref(), media_length).ok_or("NO_ORIGINAL")?;
        media_asset(&app, db, "video", path)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn get_attachment_asset(
    app: AppHandle,
    db_storage: String,
    file_name: String,
    media_length: Option<u64>,
    file_ts: Option<i64>,
) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let db = Path::new(&db_storage);
        let path = media::find_attachment(db, &file_name, media_length, file_ts)
            .ok_or("本地没有该附件，请先在微信中下载。")?;
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if !media::is_media_attachment(&ext) {
            return Err("未找到匹配的本地媒体文件".into());
        }
        media_asset(&app, db, "file", path)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn get_video_file(db_storage: String, md5: String) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let p = media::find_video_file(Path::new(&db_storage), &md5).ok_or("NO_ORIGINAL")?;
        let data = std::fs::read(&p).map_err(|e| e.to_string())?;
        use base64::Engine;
        Ok::<_, String>(base64::engine::general_purpose::STANDARD.encode(&data))
    })
    .await
    .map_err(|e| e.to_string())?
}

#[allow(dead_code)]
fn get_video_file_sync(db_storage: String, md5: String) -> Result<String, String> {
    let p = media::find_video_file(Path::new(&db_storage), &md5).ok_or("NO_ORIGINAL")?;
    let data = std::fs::read(&p).map_err(|e| e.to_string())?;
    use base64::Engine;
    Ok(base64::engine::general_purpose::STANDARD.encode(&data))
}

/// 打开微信并搜索定位到指定会话。
///
/// 旧实现是 powershell + System.Windows.Forms.SendKeys，三个死穴：
///   1. 微信最小化到托盘时 MainWindowHandle 为 0 → 脚本 exit 1，前端仍显示"已定位"；
///   2. SetForegroundWindow 被前台锁拒绝时返回值被忽略 → 按键打到了用户别的窗口；
///   3. SendKeys 发中文依赖输入法 → 群名丢字。
/// 现改为 Win32 直调（wechat_ui.rs），并把真实结果回给前端，不再假成功。
/// search_date（"YYYY-MM-DD"）存在时，进会话后再按日期搜索，列出当天消息。
#[tauri::command]
async fn open_wechat_chat(
    session_name: String,
    search_date: Option<String>,
) -> Result<wechat_ui::OpenChatResult, String> {
    // 抢前台 + 点击 + 敲键会阻塞 2~4 秒，放阻塞线程池，不卡 UI 线程
    tauri::async_runtime::spawn_blocking(move || {
        wechat_ui::open_chat(&session_name, search_date.as_deref())
    })
    .await
    .map_err(|e| e.to_string())
}

fn app_data_dir() -> PathBuf {
    dirs::data_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("wechat-ai-refinery")
}

// ---------------- 运行日志 ----------------

/// 当前允许输出的最高级别（log::LevelFilter 的判别值：Error=1 .. Trace=5）。
/// 运行时可通过设置页切换，不必重启。
static LOG_LEVEL: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(3);

fn level_filter(log_level: &str) -> log::LevelFilter {
    match log_level {
        "error" => log::LevelFilter::Error,
        "warn" => log::LevelFilter::Warn,
        "debug" => log::LevelFilter::Debug,
        _ => log::LevelFilter::Info,
    }
}

fn apply_log_level(log_level: &str) {
    let f = level_filter(log_level);
    LOG_LEVEL.store(f as usize as u8, std::sync::atomic::Ordering::Relaxed);
    log::set_max_level(f);
}

pub fn log_dir() -> PathBuf {
    config::config_dir().join("logs")
}

pub fn log_file() -> PathBuf {
    log_dir().join("app.log")
}

#[derive(Serialize)]
pub struct LogInfo {
    pub dir: String,
    pub file: String,
    pub size: u64,
    pub level: String,
}

#[tauri::command]
fn get_log_info() -> LogInfo {
    let f = log_file();
    LogInfo {
        dir: log_dir().to_string_lossy().to_string(),
        file: f.to_string_lossy().to_string(),
        size: std::fs::metadata(&f).map(|m| m.len()).unwrap_or(0),
        level: config::load().log_level,
    }
}

/// 读取日志尾部。只取最后 512KB，避免几 MB 的日志把界面卡住。
#[tauri::command]
fn read_log_tail(lines: usize) -> Result<String, String> {
    let f = log_file();
    let data = std::fs::read(&f).map_err(|e| format!("读取日志失败：{e}"))?;
    let tail = if data.len() > 512 * 1024 {
        &data[data.len() - 512 * 1024..]
    } else {
        &data[..]
    };
    let text = String::from_utf8_lossy(tail);
    let n = lines.clamp(1, 5000);
    let v: Vec<&str> = text.lines().collect();
    let start = v.len().saturating_sub(n);
    Ok(v[start..].join("\n"))
}

#[tauri::command]
fn clear_log() -> Result<(), String> {
    let _ = std::fs::create_dir_all(log_dir());
    std::fs::write(log_file(), b"").map_err(|e| format!("清空日志失败：{e}"))
}

#[tauri::command]
fn set_log_level(level: String) -> Result<String, String> {
    let lv = config::normalize_log_level(&level).to_string();
    let mut cfg = config::load();
    cfg.log_level = lv.clone();
    config::save(&cfg).map_err(|e| e.to_string())?;
    apply_log_level(&lv);
    log::info!("日志级别切换为 {lv}");
    Ok(lv)
}

#[tauri::command]
fn open_log_dir() -> Result<(), String> {
    let d = log_dir();
    std::fs::create_dir_all(&d).map_err(|e| e.to_string())?;
    #[cfg(windows)]
    {
        hidden_command("explorer").arg(&d).spawn().map_err(|e| e.to_string())?;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = &d;
        Err("unsupported".into())
    }
}

/// 重启微信 -> 等新进程 -> 启动早期挂 hook -> 轮询抓 key（路 B）。
/// 必须在微信打开数据库之前把 hook 装好，所以先杀进程再拉起。
fn restart_weixin_and_hook_capture(
    app: Option<&AppHandle>,
    sigs: &[wechat::DbSig],
    timeout_secs: u64,
) -> Result<HashMap<String, String>, String> {
    let exe = wechat::weixin_exe_path()
        .ok_or("未能定位 Weixin.exe，请在设置里配置微信安装目录或在注册表 InstallPath 写入")?;
    // 杀进程前先用当前进程的 Weixin.dll 预热特征缓存，重启后第一轮就能直接安装
    if let Some(p) = wechat::find_weixin_pid() {
        let _ = hook::probe(p);
    }
    let old_pids = wechat::find_weixin_pids();
    let _ = hidden_command("taskkill")
        .args(["/IM", "Weixin.exe", "/F"])
        .output();
    std::thread::sleep(std::time::Duration::from_secs(2));
    hidden_command(&exe)
        .spawn()
        .map_err(|e| format!("启动微信失败: {e}"))?;

    let start = std::time::Instant::now();
    let mut sessions: Vec<hook::HookSession> = Vec::new();
    let mut last_try: HashMap<u32, std::time::Instant> = HashMap::new();
    let mut found: HashMap<String, String> = HashMap::new();
    let mut last_emit = std::time::Instant::now();
    while start.elapsed().as_secs() < timeout_secs {
        if found.len() >= sigs.len() {
            break;
        }
        // 新版会拉起多个 Weixin.exe，逐个挂上（最多 4 个），避免挂错进程
        let pids = wechat::find_weixin_pids();
        let mut candidates: Vec<u32> = pids
            .iter()
            .filter(|p| !old_pids.contains(p))
            .copied()
            .collect();
        if candidates.is_empty() && old_pids.is_empty() {
            candidates = pids;
        }
        for pid in candidates.into_iter().take(4) {
            if sessions.len() >= 4 {
                break;
            }
            let can_try = last_try
                .get(&pid)
                .map(|t| t.elapsed().as_millis() >= 800)
                .unwrap_or(true);
            if !can_try {
                continue;
            }
            last_try.insert(pid, std::time::Instant::now());
            match hook::HookSession::install(pid) {
                Ok(s) => {
                    log::info!("hook: 重启后已挂到 pid={pid}");
                    sessions.push(s);
                }
                Err(e) => log::debug!("hook: 进程 {pid} 尚未就绪: {e}"),
            }
        }
        for s in sessions.iter_mut() {
            let got = s.poll(sigs);
            found.extend(got);
        }
        if let Some(app) = app {
            if last_emit.elapsed().as_secs() >= 1 {
                last_emit = std::time::Instant::now();
                let _ = app.emit(
                    "scan-progress",
                    serde_json::json!({"phase":"hook","done":found.len(),"total":sigs.len(),"found":found.len()}),
                );
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    log::info!(
        "hook: 重启抓取结束，命中 {}/{}，耗时 {:.1}s",
        found.len(),
        sigs.len(),
        start.elapsed().as_secs_f32()
    );
    Ok(found)
}

#[derive(Serialize)]
pub struct PrepareResult {
    pub out_dir: String,
    pub sessions: Vec<db::Session>,
    pub keys_source: String,
    pub total: usize,
    pub found: usize,
    pub missing: Vec<String>,
}

/// 一键准备：优先用缓存密钥，缺的才扫内存；解密后返回全账号会话列表
#[tauri::command]
async fn prepare(app: AppHandle, db_storage: String) -> Result<PrepareResult, String> {
    let db_path = PathBuf::from(&db_storage);
    let acc_name = db_path
        .parent()
        .and_then(|p| p.file_name())
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "default".into());
    let out = app_data_dir().join("decrypted").join(&acc_name);
    let vc = wechat::check_version();
    log::info!(
        "prepare: 微信版本 {}，{}",
        vc.version.as_deref().unwrap_or("未知"),
        vc.message
    );
    if !vc.supported {
        log::warn!("prepare: 当前微信版本不在支持范围，内存扫描大概率无法命中");
    }
    let sigs = wechat::build_sigs(&db_path).map_err(|e| e.to_string())?;
    log::info!("prepare: 库结构 {}", wechat::structure_report(&sigs));

    // 1) 缓存密钥验证
    let cached = config::load_keys(&db_storage);
    let mut valid: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let mut missing: Vec<wechat::DbSig> = Vec::new();
    for sig in &sigs {
        if let Some(kh) = cached.get(&sig.rel) {
            if let Ok(kb) = hex::decode(kh) {
                if kb.len() == 32 && wechat::verify_known(&kb, sig) {
                    valid.insert(sig.rel.clone(), kh.clone());
                    continue;
                }
            }
        }
        missing.push(sig.clone());
    }
    let mut source = if missing.is_empty() { "cache" } else { "scan" };
    log::info!(
        "prepare: 账号 {acc_name}，库 {} 个，密钥缓存命中 {}，缺 {}",
        sigs.len(),
        valid.len(),
        missing.len()
    );

    // 2) 缺的才抓（路 B: Hook；路 A: 内存扫描）
    if !missing.is_empty() {
        // Hook 通道已弃用（实测 4.2.1.53 抓不到 key），配置里残留的 hook 会被 load() 迁移为 scan，这里恒为 false
        let hook_mode = config::load().key_source == "hook";
        let pids = wechat::find_weixin_pids();
        let owners = wechat::db_owner_pids(&db_path);
        log::info!(
            "prepare: Weixin.exe 进程 {:?}，持有会话库的进程 {:?}，密钥方式 {}",
            pids,
            owners,
            if hook_mode { "hook" } else { "scan" }
        );
        // 持有数据库的进程优先，其余 Weixin.exe 也纳入扫描（多开/新版多进程）
        let mut scan_pids: Vec<u32> = owners.clone();
        for p in &pids {
            if !scan_pids.contains(p) {
                scan_pids.push(*p);
            }
        }
        scan_pids.truncate(8);

        // 2a) Hook 通道：先在当前运行的进程上挂一次（懒加载的库仍可能有 key 调用）
        if hook_mode {
            let hook_pids: Vec<u32> = if owners.is_empty() {
                scan_pids.iter().take(2).copied().collect()
            } else {
                owners.clone()
            };
            for pid in hook_pids {
                if valid.len() >= sigs.len() {
                    break;
                }
                let rem: Vec<wechat::DbSig> = missing
                    .iter()
                    .filter(|s| !valid.contains_key(&s.rel))
                    .cloned()
                    .collect();
                if rem.is_empty() {
                    break;
                }
                log::info!("prepare: [hook] 在 pid={pid} 上抓取（缺 {} 库）", rem.len());
                let got = hook::grab_keys(pid, &rem, 8);
                if !got.is_empty() {
                    valid.extend(got);
                    source = "hook";
                }
            }
        }

        // 2b) Hook 仍未抓齐：重启微信，启动早期挂 hook（数据库打开瞬间才能截到 key）
        let mut restarted = false;
        if hook_mode && valid.len() < sigs.len() {
            log::info!("prepare: [hook] 当前进程未抓齐，重启微信并在启动早期挂 hook");
            let rem: Vec<wechat::DbSig> = missing
                .iter()
                .filter(|s| !valid.contains_key(&s.rel))
                .cloned()
                .collect();
            match restart_weixin_and_hook_capture(Some(&app), &rem, 150) {
                Ok(got) if !got.is_empty() => {
                    valid.extend(got);
                    source = "hook";
                    restarted = true;
                }
                Ok(_) => {
                    restarted = true;
                }
                Err(e) => log::warn!("prepare: [hook] 重启抓取失败: {e}"),
            }
        }

        if restarted {
            // 2c) 重启后 hook 仍缺的库，用内存扫描补（路 A 兜底）
            if valid.len() < sigs.len() {
                let rem: Vec<wechat::DbSig> = missing
                    .iter()
                    .filter(|s| !valid.contains_key(&s.rel))
                    .cloned()
                    .collect();
                if let (Some(pid), false) = (wechat::find_weixin_pid(), rem.is_empty()) {
                    let got = tauri::async_runtime::spawn_blocking(move || {
                        wechat::scan_keys(pid, &rem, 32, true, 25, |_, _| {})
                    })
                    .await
                    .unwrap_or_default();
                    valid.extend(got);
                }
            }
        } else if scan_pids.is_empty() {
            source = "offline";
            log::warn!("prepare: 微信未运行，缺 {} 个库无法补抓", missing.len());
        } else {
            log::info!(
                "prepare: 缺 {} 个库，开始扫描 pid {:?}",
                missing.len(),
                scan_pids
            );
            for pid in scan_pids {
                if valid.len() >= sigs.len() {
                    break;
                }
                let a1 = app.clone();
                let m1: Vec<wechat::DbSig> = missing
                    .iter()
                    .filter(|s| !valid.contains_key(&s.rel))
                    .cloned()
                    .collect();
                if m1.is_empty() {
                    break;
                }
                let got = tauri::async_runtime::spawn_blocking(move || {
                    wechat::scan_keys(pid, &m1, 32, true, 60, |d, t| {
                        let _ = a1.emit(
                            "scan-progress",
                            serde_json::json!({"phase":"fast","done":d,"total":t,"found":0}),
                        );
                    })
                })
                .await
                .map_err(|e| e.to_string())?;
                log::info!("prepare: pid={pid} 快速扫描命中 {}", got.len());
                valid.extend(got);
                let still: Vec<wechat::DbSig> = missing
                    .iter()
                    .filter(|s| !valid.contains_key(&s.rel))
                    .cloned()
                    .collect();
                // 细扫：private 堆（约 240MB，优化后 ~11s），比全区域快 20 倍
                if !still.is_empty() {
                    let a2 = app.clone();
                    let s2 = still.clone();
                    let got8 = tauri::async_runtime::spawn_blocking(move || {
                        wechat::scan_keys(pid, &s2, 8, true, 90, |d, t| {
                            let _ = a2.emit(
                                "scan-progress",
                                serde_json::json!({"phase":"full","done":d,"total":t,"found":0}),
                            );
                        })
                    })
                    .await
                    .map_err(|e| e.to_string())?;
                    log::info!("prepare: pid={pid} 细扫(private)命中 {}", got8.len());
                    valid.extend(got8);
                }
                // 兜底：仍缺才扫全部区域（shared/mapped，约 930MB，慢）
                let still2: Vec<wechat::DbSig> = missing
                    .iter()
                    .filter(|s| !valid.contains_key(&s.rel))
                    .cloned()
                    .collect();
                if !still2.is_empty() {
                    let a3 = app.clone();
                    let got_all = tauri::async_runtime::spawn_blocking(move || {
                        wechat::scan_keys(pid, &still2, 16, false, 120, |d, t| {
                            let _ = a3.emit(
                                "scan-progress",
                                serde_json::json!({"phase":"full","done":d,"total":t,"found":0}),
                            );
                        })
                    })
                    .await
                    .map_err(|e| e.to_string())?;
                    log::info!("prepare: pid={pid} 全区域兜底扫描命中 {}", got_all.len());
                    valid.extend(got_all);
                }
            }
            log::info!(
                "prepare: 扫描结束，共命中 {}，仍缺 {}",
                valid.len(),
                sigs.len().saturating_sub(valid.len())
            );
        }
    }

    if valid.is_empty() {
        // 缓存里有几个库的 key（验证不过也算有），用来区分「从没抓到」和「抓过但失效」
        let cached_n = cached.len();
        let stale_n = sigs.iter().filter(|s| cached.contains_key(&s.rel)).count();
        let online = wechat::find_weixin_pid().is_some();
        let msg = if cached_n == 0 && !online {
            format!(
                "没有密钥缓存，微信也没在运行，{} 个库都解不开。打开微信并登录后再点左上角「加载」。",
                sigs.len()
            )
        } else if cached_n == 0 {
            format!(
                "没有密钥缓存，微信进程里也没扫到（{} 个库）。关闭微信→重新打开→登录→立刻点左上角「加载」，刚启动的几分钟内密钥还在内存里，抓到后会缓存，之后不必再抓。",
                sigs.len()
            )
        } else if stale_n == 0 {
            format!(
                "缓存里 {} 个库的密钥与当前库不匹配（库可能被微信重建过），内存扫描也没命中。关闭微信→重新打开→登录→立刻点左上角「加载」可重新抓取。",
                cached_n
            )
        } else {
            format!(
                "密钥不完整：{} 个库的缓存密钥验证不过，另有 {} 个库没有缓存，内存扫描未命中。关闭微信→重新打开→登录→立刻点左上角「加载」可重新抓取。",
                stale_n,
                sigs.len() - stale_n
            )
        };
        log::warn!("prepare 失败：{msg}");
        return Err(msg);
    }
    config::save_keys(&db_storage, &valid);

    // 3) 解密（各库相互独立，rayon 并行；已新鲜的文件只合并 WAL 增量）
    let decrypted = sigs
        .par_iter()
        .filter(|sig| {
            let Some(kh) = valid.get(&sig.rel) else {
                return false;
            };
            let Ok(kb) = hex::decode(kh) else {
                return false;
            };
            if kb.len() != 32 {
                return false;
            }
            let mut key = [0u8; 32];
            key.copy_from_slice(&kb);
            let src = db_path.join(std::path::PathBuf::from(&sig.rel));
            let dst = out.join(std::path::PathBuf::from(&sig.rel));
            if !db_is_fresh(&src, &dst) && crypto::decrypt_db(&src, &dst, &key).is_err() {
                return false;
            }
            let _ = crypto::merge_wal(&src, &dst, &key);
            true
        })
        .count();
    let _ = app.emit(
        "scan-progress",
        serde_json::json!({"phase":"decrypt","done":decrypted,"total":sigs.len(),"found":valid.len()}),
    );
    log::info!("prepare: 解密 {decrypted}/{}，密钥来源 {source}", sigs.len());

    // 4) 会话列表
    let sessions = db::list_sessions(&out).map_err(|e| e.to_string())?;

    // 5) 图片密钥：没有缓存就后台监听（用户在微信里看任意图片即可自动捕获）
    if config::load_media_key(&db_storage).is_none() {
        let app_w = app.clone();
        let db_w = db_storage.clone();
        let dbp = db_path.clone();
        tauri::async_runtime::spawn(async move {
            let samples = media::pick_samples(&dbp, 3);
            if samples.is_empty() {
                return;
            }
            let pids = wechat::find_weixin_pids();
            if pids.is_empty() {
                return;
            }
            let _ = app_w.emit("media-key-watch", serde_json::json!({"status": "watching"}));
            let key =
                tauri::async_runtime::spawn_blocking(move || media::find_key(&pids, &samples, 600))
                    .await
                    .ok()
                    .flatten();
            if let Some(k) = key {
                let kh = hex::encode(k);
                config::save_media_key(&db_w, &kh);
                let _ = app_w.emit("media-key-found", serde_json::json!({"key": kh}));
            }
        });
    }
    let missing: Vec<String> = sigs
        .iter()
        .filter(|s| !valid.contains_key(&s.rel))
        .map(|s| s.rel.clone())
        .collect();
    Ok(PrepareResult {
        out_dir: out.to_string_lossy().to_string(),
        sessions,
        keys_source: source.to_string(),
        total: sigs.len(),
        found: valid.len(),
        missing,
    })
}

fn finish_scan(
    app: &AppHandle,
    db_path: &Path,
    out: &Path,
    sigs: &[wechat::DbSig],
    keys: std::collections::HashMap<String, String>,
    pid: Option<u32>,
) -> Result<ScanResult, String> {
    let total = sigs.len();
    // 扫描结果之外，把缓存里仍验证通过的密钥补进来：
    // 主动抓取失败时只要缓存还完好，就不该整体报「密钥缺失」。
    let mut keys = keys;
    let cached = config::load_keys(&db_path.to_string_lossy());
    for sig in sigs {
        if keys.contains_key(&sig.rel) {
            continue;
        }
        if let Some(kh) = cached.get(&sig.rel) {
            if let Ok(kb) = hex::decode(kh) {
                if kb.len() == 32 && wechat::verify_known(&kb, sig) {
                    keys.insert(sig.rel.clone(), kh.clone());
                }
            }
        }
    }
    if keys.is_empty() {
        return Err(format!(
            "没抓到密钥，缓存里也没有可用的（{} 个库）。关闭微信→重新打开→登录→立刻点左上角「加载」；抓到一次后会缓存，之后不必再抓。",
            total
        ));
    }
    let mut decrypted = 0usize;
    for sig in sigs {
        if let Some(kh) = keys.get(&sig.rel) {
            let kb = hex::decode(kh).map_err(|e| e.to_string())?;
            let mut key = [0u8; 32];
            if kb.len() != 32 {
                continue;
            }
            key.copy_from_slice(&kb);
            let src = db_path.join(std::path::PathBuf::from(&sig.rel));
            let dst = out.join(&sig.rel);
            if let Err(e) = crypto::decrypt_db(&src, &dst, &key) {
                log::warn!("解密 {} 失败: {e}", sig.rel);
                continue;
            }
            decrypted += 1;
        }
    }
    let _ = app.emit(
        "scan-progress",
        serde_json::json!({"phase":"decrypt","done":decrypted,"total":total,"found":keys.len()}),
    );
    let missing: Vec<String> = sigs
        .iter()
        .filter(|s| !keys.contains_key(&s.rel))
        .map(|s| s.rel.clone())
        .collect();
    config::save_keys(&db_path.to_string_lossy(), &keys);
    Ok(ScanResult {
        total,
        found: keys.len(),
        missing,
        keys: keys.into_iter().map(|(k, v)| format!("{k}={v}")).collect(),
        out_dir: out.to_string_lossy().to_string(),
        pid,
    })
}

#[tauri::command]
async fn scan_and_decrypt(
    app: AppHandle,
    db_storage: String,
    out_dir: Option<String>,
) -> Result<ScanResult, String> {
    let db_path = PathBuf::from(&db_storage);
    let out = out_dir
        .map(PathBuf::from)
        .unwrap_or_else(|| app_data_dir().join("decrypted"));
    let pid = match wechat::find_weixin_pid() {
        Some(p) => p,
        None => return Err("微信未运行，请先打开微信并登录，再点击抓取".into()),
    };

    let sigs = wechat::build_sigs(&db_path).map_err(|e| e.to_string())?;

    // 第一轮 step=32
    let _ = app.emit(
        "scan-progress",
        serde_json::json!({"phase":"fast","done":0,"total":100,"found":0}),
    );
    let sigs1 = sigs.clone();
    let a1 = app.clone();
    let step32 = tauri::async_runtime::spawn_blocking(move || {
        wechat::scan_keys(pid, &sigs1, 32, true, 300, |d, tot| {
            let _ = a1.emit(
                "scan-progress",
                serde_json::json!({"phase":"fast","done":d,"total":tot,"found":0}),
            );
        })
    })
    .await
    .map_err(|e| e.to_string())?;

    let mut keys = step32;
    let missing_first: Vec<wechat::DbSig> = sigs
        .iter()
        .filter(|s| !keys.contains_key(&s.rel))
        .cloned()
        .collect();
    if !missing_first.is_empty() {
        let _ = app.emit(
            "scan-progress",
            serde_json::json!({"phase":"full","done":0,"total":100,"found":keys.len()}),
        );
        let a2 = app.clone();
        let step8 = tauri::async_runtime::spawn_blocking(move || {
            wechat::scan_keys(pid, &missing_first, 8, false, 600, |d, tot| {
                let _ = a2.emit(
                    "scan-progress",
                    serde_json::json!({"phase":"full","done":d,"total":tot,"found":0}),
                );
            })
        })
        .await
        .map_err(|e| e.to_string())?;
        keys.extend(step8);
    }

    finish_scan(&app, &db_path, &out, &sigs, keys, Some(pid))
}

/// 重启微信并从启动最早期轮询抓取（可靠兜底）
#[tauri::command]
async fn restart_and_scan(
    app: AppHandle,
    db_storage: String,
    out_dir: Option<String>,
) -> Result<ScanResult, String> {
    let db_path = PathBuf::from(&db_storage);
    let out = out_dir
        .map(PathBuf::from)
        .unwrap_or_else(|| app_data_dir().join("decrypted"));
    let sigs = wechat::build_sigs(&db_path).map_err(|e| e.to_string())?;
    let hook_mode = config::load().key_source == "hook";
    let a = app.clone();
    let a2 = app.clone();
    let sigs_poll = sigs.clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        if hook_mode {
            // 路 B：重启微信 -> 启动早期挂 hook -> 轮询；仍缺的库再用内存扫描补
            let mut keys = restart_weixin_and_hook_capture(Some(&a), &sigs_poll, 150)?;
            let pid = wechat::find_weixin_pid();
            if keys.len() < sigs_poll.len() {
                if let Some(p) = pid {
                    let rem: Vec<_> = sigs_poll
                        .iter()
                        .filter(|s| !keys.contains_key(&s.rel))
                        .cloned()
                        .collect();
                    if !rem.is_empty() {
                        keys.extend(wechat::scan_keys(p, &rem, 32, true, 25, |_, _| {}));
                    }
                }
            }
            return Ok::<_, String>((keys, pid));
        }
        let exe =
            wechat::weixin_exe_path().ok_or("未能从注册表定位 Weixin.exe，请手动启动微信")?;
        let _ = a.emit(
            "scan-progress",
            serde_json::json!({"phase":"restart","done":0,"total":100,"found":0}),
        );
        let _ = hidden_command("taskkill")
            .args(["/IM", "Weixin.exe", "/F"])
            .output();
        std::thread::sleep(std::time::Duration::from_secs(3));
        hidden_command(&exe)
            .spawn()
            .map_err(|e| format!("启动微信失败: {e}"))?;
        let mut pid = None;
        for _ in 0..40 {
            if let Some(p) = wechat::find_weixin_pid() {
                pid = Some(p);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(800));
        }
        let pid = pid.ok_or("微信启动后未能发现进程（可能需要手机确认登录）")?;
        let _ = a2.emit(
            "scan-progress",
            serde_json::json!({"phase":"poll","done":0,"total":100,"found":0}),
        );
        let keys = wechat::poll_scan(pid, &sigs_poll, 120);
        Ok::<_, String>((keys, Some(pid)))
    })
    .await
    .map_err(|e| e.to_string())??;
    let (keys, pid) = result;
    finish_scan(&app, &db_path, &out, &sigs, keys, pid)
}

/// 在资源管理器中定位并选中文件
#[tauri::command]
fn reveal_file(path: String) -> Result<(), String> {
    #[cfg(windows)]
    {
        hidden_command("explorer")
            .args(["/select,", &path])
            .spawn()
            .map_err(|e| e.to_string())?;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        Err("unsupported".into())
    }
}

/// 用系统默认程序打开文件
#[tauri::command]
fn open_file(path: String) -> Result<(), String> {
    if !original::can_open(Path::new(&path)) {
        return Err("请在文件夹中选择打开方式。".into());
    }
    tauri_plugin_opener::open_path(path, None::<&str>).map_err(|e| e.to_string())
}

#[tauri::command]
async fn get_msg_source(
    dec_dir: String,
    group_id: String,
    local_id: i64,
) -> Result<db::MsgRaw, String> {
    tauri::async_runtime::spawn_blocking(move || {
        db::dump_msg_raw(Path::new(&dec_dir), &group_id, local_id).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// 并发保护：前端 invoke 与后台 watcher 可能同时解密同一账号，
/// 写同一个 dst 文件会互相破坏，统一用一把锁串行化。
static SYNC_GUARD: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();

fn sync_guard() -> &'static std::sync::Mutex<()> {
    SYNC_GUARD.get_or_init(|| std::sync::Mutex::new(()))
}

// ---------------- 微信新消息实时监听 ----------------

struct WatcherHandle {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

static WATCHER: std::sync::Mutex<Option<WatcherHandle>> = std::sync::Mutex::new(None);

/// 停止后台监听。切换账号 / 退出时调用，线程最多 100ms 内退出。
#[tauri::command]
fn stop_watch() {
    let mut slot = WATCHER.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(h) = slot.take() {
        h.stop.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

/// 启动后台监听：每 3 秒检查源库 db / -wal 的 mtime，
/// 有变化就增量解密并 emit 事件（wechat-sync 心跳 + wechat-new 新消息）。
#[tauri::command]
fn start_watch(app: AppHandle, db_storage: String) -> Result<(), String> {
    if db_storage.trim().is_empty() {
        return Err("未选择微信数据目录".into());
    }
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    {
        let mut slot = WATCHER.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(old) = slot.take() {
            old.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        *slot = Some(WatcherHandle { stop: stop.clone() });
    }
    let app_w = app.clone();
    std::thread::Builder::new()
        .name("wechat-msg-watch".into())
        .spawn(move || {
            use std::sync::atomic::Ordering;
            let mut last_max_ts = 0i64;
            let mut first = true;
            loop {
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                if !first {
                    // 300ms 一片，收到停止信号能及时退出
                    for _ in 0..10 {
                        if stop.load(Ordering::SeqCst) {
                            return;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(300));
                    }
                }
                first = false;
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                match sync_latest_sync(db_storage.clone()) {
                    Ok(res) => {
                        let prev = last_max_ts;
                        let grew = res.max_ts > prev;
                        let bootstrap = prev == 0;
                        last_max_ts = prev.max(res.max_ts);
                        let _ = app_w.emit(
                            "wechat-sync",
                            serde_json::json!({
                                "dbStorage": db_storage,
                                "changed": res.changed,
                                "decrypted": res.decrypted,
                                "max_ts": res.max_ts,
                            }),
                        );
                        if grew && !bootstrap {
                            let _ = app_w.emit(
                                "wechat-new",
                                serde_json::json!({
                                    "dbStorage": db_storage,
                                    "max_ts": res.max_ts,
                                    "prev_max_ts": prev,
                                }),
                            );
                        }
                    }
                    // 密钥缺失 / 文件被占用：静默，下一轮再试
                    Err(_) => {}
                }
            }
        })
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// 增量同步：用缓存密钥重新解密最新库，返回是否有变化
#[tauri::command]
async fn sync_latest(db_storage: String) -> Result<SyncResult, String> {
    tauri::async_runtime::spawn_blocking(move || sync_latest_sync(db_storage))
        .await
        .map_err(|e| e.to_string())?
}

#[derive(Serialize)]
pub struct SyncResult {
    pub changed: bool,
    pub decrypted: usize,
    pub max_ts: i64,
}

fn sync_latest_sync(db_storage: String) -> Result<SyncResult, String> {
    // 命令调用与后台 watcher 串行，避免同时写同一个解密文件
    let _guard = sync_guard().lock().unwrap_or_else(|e| e.into_inner());
    let db_path = PathBuf::from(&db_storage);
    let acc_name = db_path
        .parent()
        .and_then(|p| p.file_name())
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "default".into());
    let out = app_data_dir().join("decrypted").join(&acc_name);
    let sigs = wechat::build_sigs(&db_path).map_err(|e| e.to_string())?;

    // 缓存密钥
    let cached = config::load_keys(&db_storage);
    let mut keys: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for sig in &sigs {
        if let Some(kh) = cached.get(&sig.rel) {
            if let Ok(kb) = hex::decode(kh) {
                if kb.len() == 32 && wechat::verify_known(&kb, sig) {
                    keys.insert(sig.rel.clone(), kh.clone());
                }
            }
        }
    }
    if keys.is_empty() {
        return Err("密钥缺失，请先点左上角「加载」或重新抓取".into());
    }

    // 只重新解密「源文件 mtime 变新」的库
    let mut decrypted = 0usize;
    for sig in &sigs {
        let kh = match keys.get(&sig.rel) {
            Some(k) => k,
            None => continue,
        };
        let src = db_path.join(std::path::PathBuf::from(&sig.rel));
        let dst = out.join(&sig.rel);
        // mtime 取 db 与 -wal 的最大值（微信用 WAL 模式，新消息可能只在 wal 里）
        let src_mtime = [
            src.clone(),
            PathBuf::from(format!("{}-wal", src.to_string_lossy())),
        ]
        .iter()
        .filter_map(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok())
        .max();
        let dst_mtime = std::fs::metadata(&dst).and_then(|m| m.modified()).ok();
        let need = match (src_mtime, dst_mtime) {
            (Some(s), Some(d)) => s > d,
            (Some(_), None) => true,
            _ => false,
        };
        if !need {
            continue;
        }
        let kb = match hex::decode(kh) {
            Ok(v) if v.len() == 32 => v,
            _ => continue,
        };
        let mut key = [0u8; 32];
        key.copy_from_slice(&kb);
        // 先全量解密主库，再合并 WAL 帧（拿到未 checkpoint 的新消息）
        if crypto::decrypt_db(&src, &dst, &key).is_ok() {
            let _ = crypto::merge_wal(&src, &dst, &key);
            decrypted += 1;
        }
    }

    // 取当前最新消息时间戳（所有消息分库一起算，不只看 message_0）
    let mut max_ts: i64 = 0;
    for msg_db in db::message_dbs(&out) {
        let Ok(c) = rusqlite::Connection::open(&msg_db) else {
            continue;
        };
        let tables: Vec<String> = match c
            .prepare("SELECT name FROM sqlite_master WHERE type='table' AND name LIKE 'Msg_%'")
            .and_then(|mut s| {
                s.query_map([], |r| r.get::<_, String>(0))
                    .map(|rows| rows.filter_map(|x| x.ok()).collect())
            }) {
            Ok(v) => v,
            Err(_) => continue,
        };
        for t in tables {
            if let Ok(v) = c.query_row(
                &format!("SELECT COALESCE(MAX(create_time),0) FROM \"{t}\""),
                [],
                |r| r.get::<_, i64>(0),
            ) {
                if v > max_ts {
                    max_ts = v;
                }
            }
        }
    }

    Ok(SyncResult {
        changed: decrypted > 0,
        decrypted,
        max_ts,
    })
}

#[tauri::command]
fn get_avatars(
    dec_dir: String,
    usernames: Vec<String>,
) -> Result<std::collections::HashMap<String, String>, String> {
    db::get_avatars(Path::new(&dec_dir), &usernames).map_err(|e| e.to_string())
}

#[tauri::command]
fn list_groups(dec_dir: String) -> Result<Vec<db::Group>, String> {
    db::list_groups(Path::new(&dec_dir)).map_err(|e| e.to_string())
}

/// 会话列表（含摘要/时间/条数）。前端 autoRefresh 用它刷新预览。
#[tauri::command]
fn list_sessions(dec_dir: String) -> Result<Vec<db::Session>, String> {
    db::list_sessions(Path::new(&dec_dir)).map_err(|e| e.to_string())
}

#[tauri::command]
fn dump_group(dec_dir: String, group_id: String) -> Result<Vec<db::Msg>, String> {
    db::dump_group(Path::new(&dec_dir), &group_id).map_err(|e| e.to_string())
}

/// 读取完成文案：会话类型由前端传入的类型名决定，不再固定写「群消息」。
fn dump_done_text(label: &str, total: usize) -> String {
    format!("{label}消息读取完成，共 {total} 条")
}

/// 时间筛选文案：说明总条数与本次实际送入提炼的条数。
fn filter_done_text(before: usize, after: usize) -> String {
    format!("按时间范围筛选：{before} 条中剩 {after} 条参与提炼")
}

#[tauri::command]
async fn refine_group(
    app: AppHandle,
    dec_dir: String,
    db_storage: String,
    group_id: String,
    group_name: String,
    provider_id: String,
    extra_prompt: String,
    from_ts: Option<i64>,
    to_ts: Option<i64>,
    included: Option<Vec<String>>,
    link_cookies: Option<std::collections::HashMap<String, String>>,
) -> Result<String, String> {
    let dec = PathBuf::from(&dec_dir);
    let dbp = PathBuf::from(&db_storage);
    refine_ctx::REFINE_CANCELLED.store(false, std::sync::atomic::Ordering::Relaxed);
    let kind = db::session_kind(&group_id);
    let label = refine_ctx::kind_label(kind);
    let _ = app.emit(
        "refine-progress",
        serde_json::json!({"phase":"dump","key":"dump","done":0,"total":1,"status":"pending",
            "text": format!("正在读取{label}消息…")}),
    );
    let msgs = db::dump_group(&dec, &group_id).map_err(|e| e.to_string())?;
    let _ = app.emit(
        "refine-progress",
        serde_json::json!({
            "phase":"dump","key":"dump","done":1,"total":1,"status":"ok",
            "text": dump_done_text(label, msgs.len())
        }),
    );
    let before_filter = msgs.len();
    let msgs = db::filter_by_time(&msgs, from_ts, to_ts);
    if from_ts.is_some() || to_ts.is_some() {
        let _ = app.emit(
            "refine-progress",
            serde_json::json!({
                "phase":"filter","key":"filter","done":1,"total":1,"status":"ok",
                "text": filter_done_text(before_filter, msgs.len())
            }),
        );
    }
    if msgs.is_empty() {
        return Err("所选时间范围内没有消息".into());
    }
    // 逐批回放「每条消息的读取步骤」，让右侧日志实时滚动
    {
        let total_msgs = msgs.len();
        let batch = ((total_msgs / 70).max(25)).min(200);
        let mut upto = batch.min(total_msgs);
        loop {
            let m = &msgs[upto - 1];
            let snip: String = m.body.replace(['\n', '\r'], " ").chars().take(30).collect();
            let kind_tag = if m.kind.trim().is_empty() {
                "消息"
            } else {
                m.kind.as_str()
            };
            let _ = app.emit(
                "refine-progress",
                serde_json::json!({
                    "phase":"scan","done":upto,"total":total_msgs,
                    "key": format!("scan:{upto}"), "status":"ok",
                    "text": format!("已读取 {}/{} 条 · [{}] {} {}：{}", upto, total_msgs, m.time, m.sender, kind_tag, snip)
                }),
            );
            if upto >= total_msgs {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(16));
            upto = (upto + batch).min(total_msgs);
        }
    }
    let timeline = db::render_timeline(&msgs);

    let msgs_c = msgs.clone();
    let dec_c = dec.clone();
    let dbp_c = dbp.clone();
    let gid = group_id.clone();
    let app1 = app.clone();
    let included_set: Option<std::collections::HashSet<String>> =
        included.map(|v| v.into_iter().collect());
    let gathered = tauri::async_runtime::spawn_blocking(move || {
        gather_context(
            &app1,
            &dbp_c,
            &dec_c,
            &gid,
            &msgs_c,
            included_set.as_ref(),
            link_cookies.as_ref(),
        )
    })
    .await
    .map_err(|e| e.to_string())?;

    let (images, image_notes, file_texts, link_texts) = gathered;
    if refine_ctx::cancelled() {
        let _ = app.emit(
            "refine-progress",
            serde_json::json!({"phase":"done","done":1,"status":"fail","text":"已停止提炼"}),
        );
        return Err("已取消".into());
    }

    let cfg = config::load();
    let provider = cfg
        .providers
        .iter()
        .find(|p| p.id == provider_id)
        .or_else(|| cfg.providers.first())
        .ok_or_else(|| "未配置 AI 供应商，请先到设置页添加".to_string())?
        .clone();

    let mut sys = cfg.refine_prompt.clone();
    sys.push_str(refine_ctx::kind_hint(kind));
    sys.push_str(MULTIMODAL_GUIDE);
    if !extra_prompt.trim().is_empty() {
        sys.push_str(
            "

额外要求：
",
        );
        sys.push_str(&extra_prompt);
    }

    let mut user = refine_ctx::prompt_header(&group_name, kind, msgs.len(), from_ts, to_ts);
    if !image_notes.is_empty() {
        user.push_str(&format!(
            "

【图片/视频视觉输入清单】（{} 项，随附 {} 张图）
{}",
            image_notes.len(),
            images.len(),
            image_notes.join(
                "
"
            )
        ));
    }
    if !file_texts.is_empty() {
        user.push_str(&format!(
            "

【文件正文】
{}",
            file_texts.join(
                "

"
            )
        ));
    }
    if !link_texts.is_empty() {
        user.push_str(&format!(
            "

【链接正文】
{}",
            link_texts.join(
                "

"
            )
        ));
    }
    user.push_str(&format!(
        "

【消息时间线】
{}",
        trunc_chars(&timeline, 120000)
    ));
    if config::load().redact_enabled {
        user = orders::redact_pii(&user);
    }

    let model_name = provider.model.clone();
    let _ = app.emit(
        "refine-progress",
        serde_json::json!({
            "phase":"ai","done":0,"total":1,"key":"ai","status":"pending",
            "text": format!(
                "调用 AI（{}）综合分析 {} 条消息 · {} 张图 · {} 个文件 · {} 个链接…",
                model_name, msgs.len(), images.len(), file_texts.len(), link_texts.len()
            )
        }),
    );
    let t0 = std::time::Instant::now();
    let r = tokio::select! {
        r = ai::chat_rich(&provider, &sys, &user, &images, 300) => r,
        _ = async {
            loop {
                if refine_ctx::cancelled() { break; }
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
        } => Err::<String, anyhow::Error>(anyhow::anyhow!("已取消")),
    };
    let secs = t0.elapsed().as_secs_f32();
    match &r {
        Ok(text) => {
            let _ = app.emit(
                "refine-progress",
                serde_json::json!({
                    "phase":"done","done":1,"total":1,"key":"ai","status":"ok",
                    "text": format!("分析完成，用时 {:.1} 秒，输出 {} 字", secs, text.chars().count())
                }),
            );
        }
        Err(e) => {
            let _ = app.emit(
                "refine-progress",
                serde_json::json!({
                    "phase":"ai","done":0,"total":1,"key":"ai","status":"fail",
                    "text": format!("AI 调用失败（{:.1} 秒）：{}", secs, e)
                }),
            );
        }
    }
    r.map_err(|e| e.to_string())
}

/// 提炼前扫描：本次会涉及哪些图片/视频/文件/链接（前端弹勾选框）
#[tauri::command]
async fn refine_scan_context(
    dec_dir: String,
    group_id: String,
    from_ts: Option<i64>,
    to_ts: Option<i64>,
) -> Result<Vec<refine_ctx::ContextItem>, String> {
    let dec = PathBuf::from(&dec_dir);
    tauri::async_runtime::spawn_blocking(move || {
        let msgs = db::dump_group(&dec, &group_id).map_err(|e| e.to_string())?;
        let msgs = db::filter_by_time(&msgs, from_ts, to_ts);
        Ok::<Vec<refine_ctx::ContextItem>, String>(refine_ctx::scan_items(&msgs))
    })
    .await
    .map_err(|e| e.to_string())?
}

/// 停止当前提炼（取消后续图片/文件/链接采集与 AI 请求）
#[tauri::command]
fn cancel_refine() {
    refine_ctx::REFINE_CANCELLED.store(true, std::sync::atomic::Ordering::Relaxed);
}

#[tauri::command]
fn get_config() -> config::AppConfig {
    config::load()
}

#[tauri::command]
fn save_config(cfg: config::AppConfig) -> Result<(), String> {
    config::save(&cfg).map_err(|e| e.to_string())
}

#[tauri::command]
async fn test_provider(provider: config::Provider) -> Result<String, String> {
    ai::chat(&provider, "你是助手", "回复 OK 两个字母即可")
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn list_models(provider: config::Provider) -> Result<Vec<String>, String> {
    ai::list_models(&provider).await.map_err(|e| e.to_string())
}

// ---------------- 收藏 / 商店表情 ----------------

#[derive(Serialize)]
pub struct StickerResult {
    /// 已落盘的贴纸绝对路径（前端用 asset 协议直接引用，避免 base64 占内存）
    path: String,
    mime: String,
    bytes: usize,
    cached: bool,
}

fn sticker_dir() -> PathBuf {
    config::config_dir().join("stickers")
}

fn sniff_image(b: &[u8]) -> Option<(&'static str, &'static str)> {
    if b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a") {
        return Some(("gif", "image/gif"));
    }
    if b.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]) {
        return Some(("png", "image/png"));
    }
    if b.starts_with(&[0xff, 0xd8, 0xff]) {
        return Some(("jpg", "image/jpeg"));
    }
    if b.len() > 12 && b.starts_with(b"RIFF") && &b[8..12] == b"WEBP" {
        return Some(("webp", "image/webp"));
    }
    None
}

fn get_sticker_sync(md5: String, cdn: Option<String>) -> Result<StickerResult, String> {
    let dir = sticker_dir();
    let _ = std::fs::create_dir_all(&dir);

    // 1) 本地缓存命中（只读前 16 字节判类型，不整文件载入内存）
    for ext in ["gif", "png", "jpg", "webp"] {
        let p = dir.join(format!("{md5}.{ext}"));
        if let Ok(mut f) = std::fs::File::open(&p) {
            use std::io::Read;
            let mut head = [0u8; 16];
            let n = f.read(&mut head).unwrap_or(0);
            if let Some((_, mime)) = sniff_image(&head[..n]) {
                let size = std::fs::metadata(&p).map(|m| m.len() as usize).unwrap_or(0);
                return Ok(StickerResult {
                    path: p.to_string_lossy().to_string(),
                    mime: mime.to_string(),
                    bytes: size,
                    cached: true,
                });
            }
        }
    }

    // 2) 从微信 CDN 下载（filekey 对表情长期有效）
    let url = cdn.ok_or("没有可用的表情下载地址")?;
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64)")
        .build()
        .map_err(|e| e.to_string())?;
    let resp = client
        .get(&url)
        .send()
        .map_err(|e| format!("下载失败: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("下载失败: HTTP {}", resp.status()));
    }
    let data = resp.bytes().map_err(|e| e.to_string())?.to_vec();
    let (ext, mime) = sniff_image(&data).ok_or("下载内容不是图片")?;
    let out = dir.join(format!("{md5}.{ext}"));
    std::fs::write(&out, &data).map_err(|e| e.to_string())?;
    Ok(StickerResult {
        path: out.to_string_lossy().to_string(),
        mime: mime.to_string(),
        bytes: data.len(),
        cached: false,
    })
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PrefetchResult {
    pub stickers_total: usize,
    pub stickers_cached: usize,
    pub stickers_downloaded: usize,
    pub stickers_failed: usize,
    pub images_ok: usize,
    pub images_missing: usize,
    pub videos_ok: usize,
    pub videos_missing: usize,
    /// 缺失资源的人类可读描述（附时间/发送者，方便去微信里定位后重新拉取）
    pub missing_hints: Vec<String>,
}

/// 缺失媒体清单（图片/视频分组，带时间/发送者/大小，可一键在微信定位）
#[tauri::command]
async fn missing_media(
    dec_dir: String,
    db_storage: String,
    group_id: String,
) -> Result<media_pull::MissingReport, String> {
    tauri::async_runtime::spawn_blocking(move || {
        media_pull::build_missing_report(Path::new(&db_storage), Path::new(&dec_dir), &group_id)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// 跨会话缺失媒体总览：一次扫描全部会话，按缺失总大小降序返回。
#[tauri::command]
async fn all_missing_media(
    dec_dir: String,
    db_storage: String,
) -> Result<media_pull::AllMissingSummary, String> {
    tauri::async_runtime::spawn_blocking(move || {
        media_pull::scan_all_missing(Path::new(&db_storage), Path::new(&dec_dir))
    })
    .await
    .map_err(|e| e.to_string())?
}

/// 检测微信是否新下载了媒体（用户在微信里点开过）。
/// 前端定时调用；返回新增 mp4 以及反查到对应消息 local_id，用于自动刷新。
#[tauri::command]
async fn check_new_media(dec_dir: String, db_storage: String) -> media_pull::NewMediaResult {
    tauri::async_runtime::spawn_blocking(move || {
        media_pull::check_new_media(Path::new(&db_storage), Path::new(&dec_dir))
    })
    .await
    .unwrap_or_else(|_| media_pull::NewMediaResult {
        scanned_files: 0,
        new_files: 0,
        new_local_ids: Vec::new(),
        details: vec!["检测任务失败".into()],
    })
}

/// 异步预取一个会话的全部媒体：
/// - 收藏/商店表情：微信 CDN 是明文 URL，直接下载落盘（可补齐）
/// - 图片/视频：检查本地是否已下载；缺的列入清单（微信侧走 mmtls 加密通道，第三方取不到）
#[tauri::command]
async fn prefetch_media(
    app: AppHandle,
    db_storage: String,
    dec_dir: String,
    group_id: String,
) -> Result<PrefetchResult, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let dec = PathBuf::from(&dec_dir);
        let dbp = PathBuf::from(&db_storage);
        let msgs = db::dump_group(&dec, &group_id).map_err(|e| e.to_string())?;

        let mut stickers_total = 0usize;
        let mut stickers_cached = 0usize;
        let mut stickers_downloaded = 0usize;
        let mut stickers_failed = 0usize;
        let mut images_ok = 0usize;
        let mut images_missing = 0usize;
        let mut videos_ok = 0usize;
        let mut videos_missing = 0usize;
        let mut missing_hints: Vec<String> = Vec::new();

        // ---- 表情：本地有就跳过，缺的从 CDN 下 ----
        let sticker_msgs: Vec<&db::Msg> = msgs
            .iter()
            .filter(|m| m.kind == "表情" && m.sticker_md5.is_some())
            .collect();
        stickers_total = sticker_msgs.len();
        for (i, m) in sticker_msgs.iter().enumerate() {
            let md5 = m.sticker_md5.clone().unwrap_or_default();
            let exists = ["gif", "png", "jpg", "webp"].iter().any(|ext| {
                sticker_dir().join(format!("{md5}.{ext}")).exists()
            });
            if exists {
                stickers_cached += 1;
            } else {
                match get_sticker_sync(md5.clone(), m.sticker_cdn.clone()) {
                    Ok(_) => stickers_downloaded += 1,
                    Err(_) => {
                        stickers_failed += 1;
                        missing_hints.push(format!("[{}] {}{}：表情下载失败", m.time, m.sender,
                            if m.body.is_empty() { String::new() } else { format!(" — {}", m.body) }));
                    }
                }
            }
            if i % 3 == 0 || i + 1 == stickers_total {
                let _ = app.emit(
                    "prefetch-progress",
                    serde_json::json!({
                        "phase": "stickers", "done": i + 1, "total": stickers_total,
                        "cached": stickers_cached, "downloaded": stickers_downloaded, "failed": stickers_failed,
                    }),
                );
            }
        }

        // ---- 图片：检查本地是否有原图/缩略图 ----
        for m in msgs.iter().filter(|m| m.kind == "图片") {
            let has = !media::find_media_all(&dbp, &dec, &group_id, m.local_id).is_empty();
            if has {
                images_ok += 1;
            } else {
                images_missing += 1;
                missing_hints.push(format!(
                    "[{}] {}：图片未下载（在微信里点开该消息即可缓存，随后重开会话自动读取）",
                    m.time, m.sender
                ));
            }
        }

        // ---- 视频：本体或封面任一存在即算可见 ----
        for m in msgs.iter().filter(|m| m.kind == "视频") {
            let has_video = media::local_video(&dbp, Some((&dec, &group_id, m.local_id)),
                refine_ctx::video_md5(&m.body), m.media_length).is_some();
            if has_video {
                videos_ok += 1;
            } else {
                videos_missing += 1;
                missing_hints.push(format!(
                    "[{}] {}：视频未下载（仅封面可看；在微信里播放一次即可缓存）",
                    m.time, m.sender
                ));
            }
        }

        let _ = app.emit(
            "prefetch-progress",
            serde_json::json!({
                "phase": "done",
                "stickers": stickers_total, "images": images_ok + images_missing, "videos": videos_ok + videos_missing,
            }),
        );

        Ok(PrefetchResult {
            stickers_total,
            stickers_cached,
            stickers_downloaded,
            stickers_failed,
            images_ok,
            images_missing,
            videos_ok,
            videos_missing,
            missing_hints,
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

/// 收藏/商店表情：本地缓存优先，缺失则从微信 CDN 下载并落盘
#[tauri::command]
async fn get_sticker(md5: String, cdn: Option<String>) -> Result<StickerResult, String> {
    tauri::async_runtime::spawn_blocking(move || get_sticker_sync(md5, cdn))
        .await
        .map_err(|e| e.to_string())?
}

/// 打开微信安装目录（含各版本子目录），便于查看已安装版本
#[tauri::command]
fn open_weixin_dir() -> Result<String, String> {
    let exe = wechat::weixin_exe_path().ok_or("未能定位 Weixin.exe")?;
    let dir = exe.parent().ok_or("Weixin.exe 没有父目录")?.to_path_buf();
    #[cfg(windows)]
    {
        hidden_command("explorer")
            .arg(&dir)
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    Ok(dir.to_string_lossy().to_string())
}

#[tauri::command]
fn open_url(url: String) -> Result<(), String> {
    #[cfg(windows)]
    {
        hidden_command("cmd")
            .args(["/c", "start", "", &url])
            .spawn()
            .map_err(|e| e.to_string())?;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = url;
        Err("unsupported".into())
    }
}

#[tauri::command]
fn open_path(path: String) -> Result<(), String> {
    #[cfg(windows)]
    {
        hidden_command("explorer")
            .arg(&path)
            .spawn()
            .map_err(|e| e.to_string())?;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        Err("unsupported".into())
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let init_cfg = config::load();
    apply_log_level(&init_cfg.log_level);
    let _ = std::fs::create_dir_all(log_dir());
    tauri::Builder::default()
        .plugin(
            tauri_plugin_log::Builder::default()
                // 底层放到 Trace，实际输出由 LOG_LEVEL 在运行时过滤
                .level(log::LevelFilter::Trace)
                .filter(|meta| {
                    (meta.level() as usize)
                        <= LOG_LEVEL.load(std::sync::atomic::Ordering::Relaxed) as usize
                })
                .targets([
                    tauri_plugin_log::Target::new(tauri_plugin_log::TargetKind::Stdout),
                    tauri_plugin_log::Target::new(tauri_plugin_log::TargetKind::Folder {
                        path: log_dir(),
                        file_name: Some("app".into()),
                    }),
                ])
                .rotation_strategy(tauri_plugin_log::RotationStrategy::KeepSome(5))
                .timezone_strategy(tauri_plugin_log::TimezoneStrategy::UseLocal)
                .max_file_size(4 * 1024 * 1024)
                .build(),
        )
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .invoke_handler(tauri::generate_handler![
            detect_wechat,
            detect_logged_in_account,
            get_wechat_storage_path,
            set_wechat_storage_path,
            reset_wechat_storage_path,
            account_infos,
            open_session_hint,
            lock_version,
            check_version_guard,
            guard::version_overview,
            guard::switch_weixin_version,
            env_scan,
            get_sticker,
            prefetch_media,
            missing_media,
            all_missing_media,
            check_new_media,
            get_video_asset,
            get_attachment_asset,
            wechat_pid,
            check_wechat_version,
            lock_is_enabled,
            lock_set_pin,
            lock_clear_pin,
            lock_verify_pin,
            orders::list_orders,
            orders::create_order,
            orders::confirm_order,
            orders::update_order,
            orders::set_order_status,
            orders::delete_order,
            orders::complete_orders,
            orders::list_customers,
            orders::update_customer,
            orders::list_reminders,
            orders::order_stats,
            orders::order_messages,
            orders::refine_order_messages,
            list_keys_detail,
            diagnose_storage,
            open_weixin_dir,
            orders::regenerate_order,
            orders::order_versions,
            orders::export_orders_csv,
            orders::backup_orders_now,
            orders::analyze_session_order,
            orders::orders_auto_scan,
            orders::order_reply_suggestion,
            orders::orders_service_status,
            orders::orders_service_start,
            orders::orders_service_stop,
            grab_media_key,
            get_media,
            get_media_thumb,
            preview_file_content,
            get_video_file,
            transcribe_voice,
            probe_transcription,
            get_voice,
            open_wechat_chat,
            get_video_thumb,
            original::read_attachment,
            original::attachment_action,
            reveal_file,
            open_file,
            scan_and_decrypt,
            restart_and_scan,
            prepare,
            get_avatars,
            sync_latest,
            start_watch,
            stop_watch,
            get_msg_source,
            list_groups,
            list_sessions,
            dump_group,
            refine_scan_context,
            refine_group,
            cancel_refine,
            mcp::mcp_status,
            mcp::mcp_apply,
            mcp::mcp_token,
            mcp::mcp_share,
            get_config,
            save_config,
            test_provider,
            list_models,
            open_url,
            open_path,
            get_log_info,
            read_log_tail,
            clear_log,
            set_log_level,
            open_log_dir,
        ])
        .setup(|app| {
            // 日志插件在 Builder 里注册，启动标记必须放在 setup 之后才有接收方
            log::info!(
                "app 启动，构建时间戳 {}，版本 {}",
                env!("BUILD_TS"),
                env!("CARGO_PKG_VERSION")
            );
            app.manage(mcp::init());
            // 窗口最小尺寸：配置文件的 minWidth/minHeight 在部分 DPI 缩放下不生效，
            // 运行时用 set_min_size 再兜一层（逻辑像素）。
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.set_min_size(Some(tauri::LogicalSize::new(1100.0, 620.0)));
            }
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[cfg(test)]
mod tests {
    use super::{dump_done_text, filter_done_text};

    #[test]
    fn voice_cache_separates_accounts_and_changed_audio() {
        let stem = super::voice_cache_stem(std::path::Path::new("account_a"), "chat", 1, b"audio");
        assert_eq!(stem, super::voice_cache_stem(std::path::Path::new("account_a"), "chat", 1, b"audio"));
        assert_ne!(stem, super::voice_cache_stem(std::path::Path::new("account_b"), "chat", 1, b"audio"));
        assert_ne!(stem, super::voice_cache_stem(std::path::Path::new("account_a"), "other", 1, b"audio"));
        assert_ne!(stem, super::voice_cache_stem(std::path::Path::new("account_a"), "chat", 1, b"changed"));
    }

    #[test]
    fn progress_texts_name_the_actual_session_kind() {
        assert_eq!(dump_done_text("私聊", 365), "私聊消息读取完成，共 365 条");
        assert!(!dump_done_text("私聊", 365).contains('群'));
        assert_eq!(dump_done_text("群聊", 12), "群聊消息读取完成，共 12 条");
        assert_eq!(filter_done_text(365, 71), "按时间范围筛选：365 条中剩 71 条参与提炼");
    }
}
