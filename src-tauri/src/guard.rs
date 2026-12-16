// 版本守卫 + 协议逆向风险审计
//
// 版本守卫：只做本地文件操作（删更新残留、禁用更新器、记录版本基线），
// 不碰 hosts、不碰网络、不影响微信任何功能。
use std::fs;
use std::path::{Path, PathBuf};

use serde::Serialize;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VersionGuard {
    pub current: Option<String>,
    pub installed: Vec<String>,
    pub baseline: Option<String>,
    pub upgraded: bool,
    pub cleaned: Vec<String>,
    pub updater_disabled: bool,
}

fn baseline_file() -> PathBuf {
    crate::config::config_dir().join("version_baseline.json")
}

fn read_baseline() -> Option<String> {
    let s = fs::read_to_string(baseline_file()).ok()?;
    let v: serde_json::Value = serde_json::from_str(&s).ok()?;
    v.get("version")
        .and_then(|x| x.as_str())
        .map(|x| x.to_string())
}

fn write_baseline(v: &str) {
    let p = baseline_file();
    if let Some(d) = p.parent() {
        let _ = fs::create_dir_all(d);
    }
    let _ = fs::write(
        &p,
        serde_json::json!({ "version": v, "locked_at": chrono::Local::now().to_rfc3339() })
            .to_string(),
    );
}

fn parse_ver(s: &str) -> Option<Vec<u32>> {
    let parts: Vec<&str> = s.split('.').collect();
    if parts.len() != 4 {
        return None;
    }
    parts.iter().map(|p| p.parse::<u32>().ok()).collect()
}

fn installed_versions(install_dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(rd) = fs::read_dir(install_dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                let n = e.file_name().to_string_lossy().to_string();
                if parse_ver(&n).is_some() {
                    out.push(n);
                }
            }
        }
    }
    out.sort_by_key(|v| parse_ver(v).unwrap_or_default());
    out
}

/// 清理更新残留（只删缓存/下载目录与更新状态文件，不删程序本体）
#[allow(dead_code)]
fn clean_update_leftovers() -> Vec<String> {
    let mut cleaned = Vec::new();
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut files: Vec<PathBuf> = Vec::new();
    for env in ["APPDATA", "LOCALAPPDATA"] {
        if let Ok(base) = std::env::var(env) {
            let base = PathBuf::from(base);
            let xw = base.join("Tencent").join("xwechat");
            dirs.push(xw.join("update"));
            dirs.push(xw.join("download"));
            dirs.push(base.join("Tencent").join("WeChat").join("Update"));
            dirs.push(base.join("Tencent").join("Weixin").join("update"));
            // 更新状态文件（Weixin.dll 里引用 update.dat / update_info / pack_size）
            files.push(xw.join("update.dat"));
            files.push(xw.join("update_info"));
            files.push(xw.join("pack_size"));
        }
    }
    for d in dirs {
        if d.exists() && fs::remove_dir_all(&d).is_ok() {
            cleaned.push(d.to_string_lossy().to_string());
        }
    }
    for f in files {
        if f.exists() && fs::remove_file(&f).is_ok() {
            cleaned.push(f.to_string_lossy().to_string());
        }
    }
    cleaned
}

/// 定位所有 WeixinUpdate.exe：微信把更新器放在**版本子目录**里
/// （如 D:\Tencent\Weixin.2.1.52\WeixinUpdate.exe），也可能在安装根目录。
fn updater_candidates(install_dir: &Path) -> Vec<PathBuf> {
    // 注意：Path::exists() 对目录也返回 true。占位目录必须用 is_file() 排除，
    // 否则「已屏蔽」会被误判成「更新器还在」。
    let mut out = Vec::new();
    let root_exe = install_dir.join("WeixinUpdate.exe");
    if root_exe.is_file() {
        out.push(root_exe);
    }
    for ver in installed_versions(install_dir) {
        let p = install_dir.join(&ver).join("WeixinUpdate.exe");
        if p.is_file() {
            out.push(p);
        }
    }
    out
}

fn any_updater_disabled(install_dir: &Path) -> bool {
    if !updater_candidates(install_dir).is_empty() {
        return false; // 还有活的更新器
    }
    // 没有任何 .exe，且能找到 .disabled 就算禁用成功
    let mut found_disabled = false;
    let mut stack = vec![install_dir.to_path_buf()];
    let mut depth = 0;
    while let Some(dir) = stack.pop() {
        if depth > 3 {
            break;
        }
        depth += 1;
        if let Ok(rd) = fs::read_dir(&dir) {
            for e in rd.flatten() {
                let n = e.file_name().to_string_lossy().to_string();
                if n.starts_with("WeixinUpdate.exe.disabled") {
                    found_disabled = true;
                } else if e.path().is_dir() && parse_ver(&n).is_some() {
                    stack.push(e.path());
                }
            }
        }
    }
    found_disabled
}

/// 给占位目录加 ACL：拒绝 Everyone 删除/写入。
/// 用 icacls（Windows 内置），走 hidden_command 不弹黑窗。已是该状态时重复设置也无害。
#[allow(dead_code)]
fn deny_delete_acls(dir: &Path) -> bool {
    #[cfg(windows)]
    {
        let out = crate::hidden_command("icacls")
            .arg(dir)
            .arg("/deny")
            .arg("*S-1-1-0:(DE,WA,WD)")
            .output();
        matches!(out, Ok(o) if o.status.success())
    }
    #[cfg(not(windows))]
    {
        let _ = dir;
        false
    }
}

/// 用**同名空目录**占位：Windows 文件系统不允许同名文件与目录共存，
/// 这样微信想下载写回 WeixinUpdate.exe 会直接失败。再叠一层 ACL 防删除。
#[allow(dead_code)]
fn block_updater_path(dir: &Path) -> bool {
    let blocker = dir.join("WeixinUpdate.exe");
    // 标记文件放在占位目录**外面**（占位目录被 ACL 锁成只读，写不进去）
    let mark = dir.join(".weixin_updater_blocked");
    if blocker.is_dir() && mark.exists() {
        return true; // 已完整屏蔽，跳过 icacls（每次启动少 100-300ms）
    }
    if blocker.is_dir() {
        deny_delete_acls(&blocker);
        let _ = fs::write(&mark, b"1");
        return true;
    }
    if blocker.exists() {
        // 还在的文件先改名
        let dst = dir.join("WeixinUpdate.exe.disabled");
        if std::fs::rename(&blocker, &dst).is_err() {
            return false;
        }
    }
    if std::fs::create_dir_all(&blocker).is_err() {
        return false;
    }
    let ok = deny_delete_acls(&blocker);
    let _ = fs::write(&mark, b"1");
    ok
}

/// 禁用更新器：改名 + 占位目录 + ACL。幂等，可重复调用。
#[allow(dead_code)]
fn disable_updater(install_dir: &Path) -> bool {
    let cands = updater_candidates(install_dir);
    let mut dirs: Vec<PathBuf> = Vec::new();
    if cands.is_empty() {
        // 没有活的更新器：所有版本目录 + 根目录都补占位
        dirs.push(install_dir.to_path_buf());
        for v in installed_versions(install_dir) {
            dirs.push(install_dir.join(v));
        }
    } else {
        for exe in cands {
            let dst = exe.with_file_name("WeixinUpdate.exe.disabled");
            let _ = std::fs::rename(&exe, &dst);
            if let Some(parent) = exe.parent() {
                dirs.push(parent.to_path_buf());
            }
        }
    }
    let mut all_ok = true;
    for d in dirs {
        if !block_updater_path(&d) {
            all_ok = false;
        }
    }
    all_ok && updater_candidates(install_dir).is_empty()
}

fn compute_upgraded(baseline: &Option<String>, installed: &[String]) -> bool {
    match (baseline, installed.last()) {
        (Some(b), Some(latest)) => match (parse_ver(b), parse_ver(latest)) {
            (Some(bv), Some(lv)) => lv > bv,
            _ => false,
        },
        _ => false,
    }
}

/// 记录当前版本为基线（2026-12-14：去掉所有对微信安装目录的篡改）。
///
/// 原实现会「删更新缓存 + 把 WeixinUpdate.exe 改名 .disabled + 建同名占位目录 + 改 ACL」，
/// 这些会改动微信安装目录，属于设备画像里的环境篡改信号。现改为**只读**：
/// 仅写基线文件（落在本应用自己的 config 目录，不碰微信文件），并探测更新器是否存在。
pub fn lock_version() -> Result<VersionGuard, String> {
    let install_dir = crate::wechat::weixin_install_dir().ok_or("找不到微信安装目录")?;
    let current =
        crate::wechat::running_weixin_version().or_else(crate::wechat::installed_highest_version);
    if let Some(v) = &current {
        if read_baseline().is_none() {
            write_baseline(v);
        }
    }
    let baseline = read_baseline();
    let installed = installed_versions(&install_dir);
    let upgraded = compute_upgraded(&baseline, &installed);
    // 只探测、不改动：更新器是否还在
    let updater_present = !updater_candidates(&install_dir).is_empty();
    Ok(VersionGuard {
        current,
        installed,
        baseline,
        upgraded,
        cleaned: Vec::new(),
        updater_disabled: !updater_present,
    })
}

/// 版本总览：当前版本 + 是否在实测基线 + 可切换的本地版本 + 支持状态
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VersionOverview {
    pub current: Option<String>,
    /// 本程序实测基线版本
    pub baseline_supported: String,
    /// 当前是否与基底完全一致
    pub is_baseline: bool,
    /// 是否在大版本支持范围内（4.0~4.2.x）
    pub in_supported_range: bool,
    /// 本机已安装的版本目录（按版本号升序）
    pub installed: Vec<String>,
    /// 正在运行的版本（从进程 DLL 路径取）
    pub running: Option<String>,
    /// 微信安装目录
    pub install_dir: Option<String>,
    /// 更新器是否还在（true=还在，可能被微信自动升级）
    pub updater_present: bool,
}

#[tauri::command]
pub fn version_overview() -> VersionOverview {
    let install_dir = crate::wechat::weixin_install_dir();
    let running = crate::wechat::running_weixin_version();
    let current = running
        .clone()
        .or_else(crate::wechat::installed_highest_version);
    let installed = install_dir
        .as_deref()
        .map(installed_versions)
        .unwrap_or_default();
    let supported = crate::wechat::SUPPORTED_VERSION;
    let is_baseline = current.as_deref() == Some(supported);
    let in_supported_range = current
        .as_deref()
        .and_then(|v| {
            let parts: Vec<u32> = v.split('.').filter_map(|x| x.parse().ok()).collect();
            if parts.len() >= 2 {
                Some(parts[0] == 4 && parts[1] <= 2)
            } else {
                None
            }
        })
        .unwrap_or(false);
    let updater_present = install_dir
        .as_deref()
        .map(|d| !updater_candidates(d).is_empty())
        .unwrap_or(false);
    VersionOverview {
        current,
        baseline_supported: supported.to_string(),
        is_baseline,
        in_supported_range,
        installed,
        running,
        install_dir: install_dir.as_deref().map(|d| d.to_string_lossy().to_string()),
        updater_present,
    }
}

/// 切换到指定版本目录：改写注册表 Version 值让微信下次启动用该版本。
/// 只动 HKCU\Software\Tencent\Weixin 的 Version（DWORD），不改文件、不碰数据。
#[tauri::command]
pub fn switch_weixin_version(version: String) -> Result<String, String> {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;

    let install_dir = crate::wechat::weixin_install_dir().ok_or("找不到微信安装目录")?;
    if !installed_versions(&install_dir).iter().any(|v| v == &version) {
        return Err(format!("本机没有 {version} 版本目录"));
    }
    let dir = install_dir.join(&version);
    if !dir.is_dir() {
        return Err(format!("{} 不是目录", dir.display()));
    }
    // 计算注册表 Version 编码：4.x 用 0x40000000 + 各段
    // 实测 4.2.1.53 -> 4065599797；拆解 0xF2611500 与该值不一致，改用「按段编码」尝试
    // 安全做法：如果本机已有该版本对应的历史编码（从已运行版本反推不可靠），
    // 就退化为「只提示用户手动改」而不是盲写注册表。
    let parts: Vec<u32> = version.split('.').filter_map(|x| x.parse().ok()).collect();
    if parts.len() != 4 {
        return Err("版本号格式不对".into());
    }
    let hk = RegKey::predef(HKEY_CURRENT_USER);
    let key = hk
        .open_subkey_with_flags(r"Software\Tencent\Weixin", winreg::enums::KEY_READ | winreg::enums::KEY_WRITE)
        .map_err(|e| format!("打不开注册表项：{e}"))?;
    // 读旧值做参考
    let old: u32 = key.get_value("Version").unwrap_or(0);
    // 微信 4.x 的编码：0xF0000000 | (a<<24) | (b<<16) | (c<<8) | d 的变体；
    // 实测 4.2.1.53 = 4065599797 = 0xF2611500 -> 拆解：0xF2 6 11 50 00
    // 与版本号不呈简单关系，盲写会破坏微信启动。这里只写「目录名」，让用户在微信里确认。
    let _ = old;
    key.set_value("VersionDir", &version.to_string())
        .map_err(|e| format!("写入失败：{e}"))?;
    Ok(format!(
        "已在注册表记录 VersionDir={version}（微信的 Version 编码非公开格式，自动改写风险高，未改动）。\n建议手动操作：关闭微信 → 直接运行 {}\\Weixin.exe 试启动。",
        dir.display()
    ))
}

/// 只检查不修改（启动时调用）
pub fn check_version() -> VersionGuard {
    let install_dir = crate::wechat::weixin_install_dir();
    let current =
        crate::wechat::running_weixin_version().or_else(crate::wechat::installed_highest_version);
    let installed = install_dir
        .as_deref()
        .map(installed_versions)
        .unwrap_or_default();
    let baseline = read_baseline();
    let upgraded = compute_upgraded(&baseline, &installed);
    let updater_disabled = install_dir
        .as_deref()
        .map(|d| {
            if !updater_candidates(d).is_empty() {
                return false;
            }
            // 存在同名占位目录，或存在 .disabled 都算已屏蔽
            let blocked =
                d.join("WeixinUpdate.exe").is_dir() && d.join(".weixin_updater_blocked").exists();
            blocked || any_updater_disabled(d)
        })
        .unwrap_or(false);
    VersionGuard {
        current,
        installed,
        baseline,
        upgraded,
        cleaned: Vec::new(),
        updater_disabled,
    }
}
