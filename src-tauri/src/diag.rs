// 诊断工具公共辅助：动态定位「当前这台设备」的账号与解密目录，
// 不写死任何 wxid / 路径。所有 src/bin 下的调试工具都从这里取上下文。
use std::path::PathBuf;

/// 应用数据目录（%APPDATA%\wechat-ai-refinery）
pub fn app_data_dir() -> PathBuf {
    dirs::data_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("wechat-ai-refinery")
}

/// 当前设备的解密根目录（其下每个子目录是一个账号，如 <wxid>_<后缀>）
pub fn decrypted_root() -> PathBuf {
    app_data_dir().join("decrypted")
}

/// 列出本机所有已解密的账号目录名
pub fn decrypted_accounts() -> Vec<String> {
    let root = decrypted_root();
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&root) {
        for e in rd.flatten() {
            if e.path().is_dir() {
                out.push(e.file_name().to_string_lossy().to_string());
            }
        }
    }
    out.sort();
    out
}

/// 取当前设备的解密目录：
/// 1) 命令参数 --account=<名> 指定
/// 2) 环境变量 WECHAT_DEC_DIR
/// 3) 解密根下若只有一个账号目录，直接用它
/// 4) 配置里已选的账号（db_storage 的上一层目录名）对应的解密目录
/// 5) 解密根下最新的账号目录
pub fn current_dec_dir() -> PathBuf {
    // 1) 参数
    for arg in std::env::args().skip(1) {
        if let Some(name) = arg.strip_prefix("--account=") {
            return decrypted_root().join(name);
        }
    }
    // 2) 环境变量
    if let Ok(p) = std::env::var("WECHAT_DEC_DIR") {
        if !p.trim().is_empty() {
            return PathBuf::from(p);
        }
    }
    let accounts = decrypted_accounts();
    // 3) 只有一个
    if accounts.len() == 1 {
        return decrypted_root().join(&accounts[0]);
    }
    // 4) 配置里选的账号
    let cfg = crate::config::load();
    if !cfg.db_storage.is_empty() {
        if let Some(name) = PathBuf::from(&cfg.db_storage)
            .parent()
            .and_then(|p| p.file_name())
            .map(|s| s.to_string_lossy().to_string())
        {
            let cand = decrypted_root().join(&name);
            if cand.is_dir() {
                return cand;
            }
        }
    }
    // 5) 最新修改的账号目录
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    for name in &accounts {
        let p = decrypted_root().join(name);
        if let Ok(md) = std::fs::metadata(&p).and_then(|m| m.modified()) {
            if best.as_ref().map(|(t, _)| md > *t).unwrap_or(true) {
                best = Some((md, p));
            }
        }
    }
    if let Some((_, p)) = best {
        return p;
    }
    // 兜底：解密根本身（调用方会报「打不开」）
    decrypted_root()
}

/// 当前设备的 db_storage 路径（从配置读；空则用 wechat 自动识别）
pub fn current_db_storage() -> String {
    let cfg = crate::config::load();
    if !cfg.db_storage.trim().is_empty() {
        return cfg.db_storage.clone();
    }
    // 配置为空：现场识别一次
    crate::wechat::detect_roots()
        .into_iter()
        .flat_map(|r| r.accounts)
        .next()
        .map(|a| a.db_storage)
        .unwrap_or_default()
}

/// 当前设备已选账号的目录名（如 ZWHxxxx_xxxx），用于 orders 的 account 过滤
pub fn current_account_name() -> String {
    let db = current_db_storage();
    PathBuf::from(&db)
        .parent()
        .and_then(|p| p.file_name())
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default()
}

/// 若命令行给了 --kw=xxx 就用它，否则返回默认关键词
pub fn arg_or(flag: &str, fallback: &str) -> String {
    for arg in std::env::args().skip(1) {
        if let Some(v) = arg.strip_prefix(&format!("--{flag}=")) {
            return v.to_string();
        }
    }
    fallback.to_string()
}

/// 打印上下文，方便确认工具作用于哪台机器/哪个账号
pub fn print_context(dec: &std::path::Path) {
    println!("[diag] 解密目录: {}", dec.display());
    println!("[diag] 数据库: {}", current_db_storage());
}