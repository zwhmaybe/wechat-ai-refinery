// 配置持久化：AI 供应商 + 微信路径
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Provider {
    pub id: String,
    pub name: String,
    #[serde(default = "default_protocol")]
    pub protocol: String, // openai | anthropic
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    #[serde(default = "default_temp")]
    pub temperature: f32,
    #[serde(default = "default_max_tokens")]
    pub max_tokens: u32,
    #[serde(default)]
    pub extra_headers: Vec<Vec<String>>, // [[name, value]]
}

fn default_protocol() -> String {
    "openai".into()
}
fn default_temp() -> f32 {
    0.3
}
fn default_max_tokens() -> u32 {
    4096
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AppConfig {
    #[serde(default)]
    pub providers: Vec<Provider>,
    #[serde(default)]
    pub active_provider: String,
    #[serde(default)]
    pub db_storage: String,
    #[serde(default)]
    pub decrypted_dir: String,
    #[serde(default)]
    pub refine_prompt: String,
    /// 手动指定微信数据根目录；留空时从微信注册表和系统默认路径自动识别。
    #[serde(default)]
    pub wechat_storage_path: String,
    /// 手动指定微信安装目录（如 D:\Tencent\Weixin）；留空时从注册表 InstallPath 读取。
    #[serde(default)]
    pub wechat_install_path: String,
    /// OpenAI 兼容音频转写模型名称。
    #[serde(default)]
    pub transcription_model: String,
    /// 音频转写使用的供应商 id；留空表示跟随当前提炼供应商。
    #[serde(default)]
    pub transcription_provider: String,
    /// 日志级别：error | warn | info | debug（空 = info）
    #[serde(default)]
    pub log_level: String,
    /// 订单助手：新消息到达时自动识别是否包含订单
    #[serde(default)]
    pub order_auto: bool,
    /// 订单识别提示词；空则使用内置默认
    #[serde(default)]
    pub order_prompt: String,
    /// 订单清洗用的模型名；空则跟随供应商默认模型
    #[serde(default)]
    pub order_model: String,
    /// 订单触发关键词（逗号/换行分隔）：只有新消息命中关键词的会话才送 AI 分析
    #[serde(default)]
    pub order_keywords: String,
    /// 订单跟进超时阈值（小时），用于待跟进提醒
    #[serde(default)]
    pub order_followup_hours: u32,
    /// 提炼发送前脱敏（手机号 / 身份证 / 银行卡 / 邮箱）
    #[serde(default)]
    pub redact_enabled: bool,
    /// 密钥获取方式：scan（内存扫描，默认）| hook（Hook 抓取，实验）
    #[serde(default)]
    pub key_source: String,
    /// 确认订单后 POST 的 webhook 地址；空则不推送
    #[serde(default)]
    pub order_webhook: String,
    /// 应用锁：PIN 的 SHA-256 哈希（hex）与盐；为空表示未启用
    #[serde(default)]
    pub lock_pin_hash: String,
    #[serde(default)]
    pub lock_pin_salt: String,
}

const LOG_LEVELS: [&str; 4] = ["error", "warn", "info", "debug"];

/// 归一化日志级别字符串，非法值回退 info
pub fn normalize_log_level(s: &str) -> &'static str {
    let s = s.trim().to_ascii_lowercase();
    LOG_LEVELS
        .iter()
        .copied()
        .find(|x| *x == s)
        .unwrap_or("info")
}

pub fn config_dir() -> PathBuf {
    dirs::data_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("wechat-ai-refinery")
}

pub fn config_path() -> PathBuf {
    config_dir().join("config.json")
}

/// 旧版默认提示词。读配置时识别并升级，用户自己改过的内容不动。
pub const LEGACY_REFINE_PROMPT: &str = "你是企业培训/会议群聊的信息提炼助手。请把下面这个微信群的消息时间线提炼成结构化中文文档，要求：
1. 群基本信息（性质、参与者角色、时间跨度）
2. 按主题归类核心内容，保留所有可复用的实操步骤、Prompt 原文、工具名、链接
3. 关键结论与行动项
4. 不要编造，只基于原文
输出 Markdown。";

pub fn default_refine_prompt() -> String {
    "你是微信会话的信息提炼助手。请把下面这段会话消息时间线提炼成结构化中文文档，要求：
1. 会话基本信息（类型、参与者、时间跨度）
2. 按主题归类核心内容，保留所有可复用的实操步骤、Prompt 原文、工具名、链接
3. 关键结论与行动项
4. 不要编造，只基于原文
输出 Markdown。"
        .to_string()
}

pub fn default_order_keywords() -> String {
    "下单,订货,订购,要货,拿货,采购,订单,来一单,要一箱,要多少,发货,付款,定金,尾款".to_string()
}

pub fn load() -> AppConfig {
    let p = config_path();
    if let Ok(s) = fs::read_to_string(&p) {
        if let Ok(mut cfg) = serde_json::from_str::<AppConfig>(&s) {
            if cfg.refine_prompt.is_empty() || cfg.refine_prompt == LEGACY_REFINE_PROMPT {
                cfg.refine_prompt = default_refine_prompt();
            }
            cfg.log_level = normalize_log_level(&cfg.log_level).to_string();
            if cfg.transcription_model.trim().is_empty() {
                cfg.transcription_model = "whisper-1".into();
            }
            if cfg.order_followup_hours == 0 {
                cfg.order_followup_hours = 24;
            }
            if cfg.order_keywords.trim().is_empty() {
                cfg.order_keywords = default_order_keywords();
            }
            // Hook 通道已弃用（4.2.1.53 实测定位到的特征不是真实密钥入口，抓不到 key）
            // 旧配置里残留的 hook 一律迁移回 scan，避免每次加载都尝试无效通道
            if cfg.key_source.trim().is_empty() || cfg.key_source == "hook" {
                cfg.key_source = "scan".into();
            }
            return cfg;
        }
    }
    let mut cfg = AppConfig::default();
    cfg.refine_prompt = default_refine_prompt();
    cfg.log_level = "info".into();
    cfg.transcription_model = "whisper-1".into();
    cfg.order_followup_hours = 24;
    cfg.order_keywords = default_order_keywords();
    cfg.key_source = "scan".into();
    cfg
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_group_prompt_is_upgraded_to_session_neutral_default() {
        assert!(LEGACY_REFINE_PROMPT.contains("群聊"));
        let now = default_refine_prompt();
        assert!(now.contains("会话基本信息"));
        assert!(!now.contains("群聊") && !now.contains("微信群"));
    }
}

pub fn save(cfg: &AppConfig) -> anyhow::Result<()> {
    std::fs::create_dir_all(config_dir())?;
    let s = serde_json::to_string_pretty(cfg)?;
    std::fs::write(config_path(), s)?;
    Ok(())
}

// ---------------- 密钥缓存 ----------------

pub fn keys_cache_file() -> PathBuf {
    config_dir().join("keys.json")
}

/// 缓存键比较用的路径归一化：Windows 路径不区分大小写，斜杠与末尾分隔符也不该影响命中。
fn normalize_cache_key(s: &str) -> String {
    let mut x = s.trim().replace('/', "\\");
    while x.len() > 3 && x.ends_with('\\') {
        x.pop();
    }
    x.to_lowercase()
}

fn find_cached_key<'a>(m: &'a serde_json::Value, db_storage: &'a str) -> Option<&'a str> {
    let obj = m.as_object()?;
    if obj.contains_key(db_storage) {
        return Some(db_storage);
    }
    let want = normalize_cache_key(db_storage);
    obj.keys()
        .find(|k| normalize_cache_key(k) == want)
        .map(|k| k.as_str())
}

pub fn load_keys(db_storage: &str) -> std::collections::HashMap<String, String> {
    load_keys_from(&keys_cache_file(), db_storage)
}

/// 从指定缓存文件读密钥（测试注入临时路径，避免读写真实 keys.json）
fn load_keys_from(
    p: &std::path::Path,
    db_storage: &str,
) -> std::collections::HashMap<String, String> {
    let m: serde_json::Value = fs::read_to_string(p)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    find_cached_key(&m, db_storage)
        .and_then(|k| m.get(k))
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default()
}

fn merge_keys_into(
    m: &mut serde_json::Value,
    db_storage: &str,
    keys: &std::collections::HashMap<String, String>,
) {
    let cache_key = find_cached_key(m, db_storage)
        .map(|s| s.to_string())
        .unwrap_or_else(|| db_storage.to_string());
    let mut cur: std::collections::HashMap<String, String> = m
        .get(&cache_key)
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();
    cur.extend(keys.iter().map(|(k, v)| (k.clone(), v.clone())));
    if let Ok(v) = serde_json::to_value(&cur) {
        m[cache_key] = v;
    }
}

/// 合并写入：保留该账号下已有的库密钥，只覆盖同名项。
/// 不能整体替换——一次「只验证到部分库」的运行会把其它库的密钥永久裁掉。
pub fn save_keys(db_storage: &str, keys: &std::collections::HashMap<String, String>) {
    save_keys_to(&keys_cache_file(), db_storage, keys)
}

/// 写到指定缓存文件（测试注入临时路径，避免污染真实 keys.json）
fn save_keys_to(
    p: &std::path::Path,
    db_storage: &str,
    keys: &std::collections::HashMap<String, String>,
) {
    let mut m: serde_json::Value = fs::read_to_string(p)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(serde_json::json!({}));
    merge_keys_into(&mut m, db_storage, keys);
    if let Some(dir) = p.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let _ = fs::write(p, serde_json::to_string_pretty(&m).unwrap_or_default());
}

#[cfg(test)]
mod key_cache_tests {
    use super::*;

    fn map(pairs: &[(&str, &str)]) -> std::collections::HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn merge_keeps_other_db_keys() {
        let acct = "D:\\tmp\\acct\\db_storage";
        let mut m = serde_json::json!({});
        merge_keys_into(&mut m, acct, &map(&[("message\\message_0.db", "aa"), ("session\\session.db", "bb")]));
        merge_keys_into(&mut m, acct, &map(&[("session\\session.db", "cc")]));
        let got: std::collections::HashMap<String, String> =
            serde_json::from_value(m[acct].clone()).unwrap();
        assert_eq!(got.len(), 2);
        assert_eq!(got["message\\message_0.db"], "aa");
        assert_eq!(got["session\\session.db"], "cc");
    }

    #[test]
    fn merge_does_not_touch_other_accounts() {
        let mut m = serde_json::json!({"X": {"session\\session.db": "11"}});
        merge_keys_into(&mut m, "Y", &map(&[("session\\session.db", "22")]));
        assert_eq!(m["X"]["session\\session.db"], "11");
        assert_eq!(m["Y"]["session\\session.db"], "22");
    }

    #[test]
    fn cache_key_matches_case_slash_and_trailing_separator_variants() {
        let m = serde_json::json!({
            "D:\\wx_data\\xwechat_files\\acct\\db_storage": {"session\\session.db": "aa"}
        });
        for variant in [
            "d:/wx_data/xwechat_files/acct/db_storage",
            "D:\\wx_data\\xwechat_files\\acct\\db_storage\\",
            "D:\\wx_data\\xwechat_files\\acct\\db_storage",
        ] {
            let k = find_cached_key(&m, variant).expect("should hit cache");
            assert_eq!(m[k]["session\\session.db"], "aa");
        }
        assert!(find_cached_key(&m, "D:\\other\\db_storage").is_none());
    }

    #[test]
    fn merge_into_canonical_key_preserves_others() {
        let mut m = serde_json::json!({
            "D:\\Weixin\\xwechat_files\\acct\\db_storage": {"session\\session.db": "old", "contact\\contact.db": "keep"}
        });
        merge_keys_into(
            &mut m,
            "d:/weixin/xwechat_files/acct/db_storage/",
            &map(&[("session\\session.db", "new")]),
        );
        assert_eq!(m.as_object().unwrap().len(), 1);
        let v = &m["D:\\Weixin\\xwechat_files\\acct\\db_storage"];
        assert_eq!(v["session\\session.db"], "new");
        assert_eq!(v["contact\\contact.db"], "keep");
    }

    // 持久化测试：用临时文件，绝不读写真实 %APPDATA%\\keys.json
    #[test]
    fn save_then_load_roundtrip_on_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("keys.json");
        let acct = "D:\\acct\\db_storage";
        let k1 = map(&[("message\\message_0.db", "aaa"), ("session\\session.db", "bbb")]);
        save_keys_to(&p, acct, &k1);
        let got = load_keys_from(&p, acct);
        assert_eq!(got.len(), 2);
        assert_eq!(got["session\\session.db"], "bbb");
        // 再写一次只更新一个库，另一个必须保留
        save_keys_to(&p, acct, &map(&[("session\\session.db", "ccc")]));
        let got2 = load_keys_from(&p, acct);
        assert_eq!(got2.len(), 2, "不应裁掉其它库");
        assert_eq!(got2["session\\session.db"], "ccc");
        assert_eq!(got2["message\\message_0.db"], "aaa");
    }

    #[test]
    fn load_from_missing_file_returns_empty() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("nope.json");
        assert!(load_keys_from(&p, "D:\\anything").is_empty());
    }

    #[test]
    fn two_accounts_do_not_leak_into_each_other() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("keys.json");
        save_keys_to(&p, "D:\\a\\db_storage", &map(&[("session\\session.db", "aa")]));
        save_keys_to(&p, "E:\\b\\db_storage", &map(&[("session\\session.db", "bb")]));
        assert_eq!(load_keys_from(&p, "D:\\a\\db_storage")["session\\session.db"], "aa");
        assert_eq!(load_keys_from(&p, "E:\\b\\db_storage")["session\\session.db"], "bb");
        assert!(load_keys_from(&p, "F:\\c\\db_storage").is_empty());
    }
}

// ---------------- 图片密钥缓存 ----------------

pub fn media_keys_file() -> PathBuf {
    config_dir().join("media_keys.json")
}

pub fn save_media_key(db_storage: &str, key_hex: &str) {
    let p = media_keys_file();
    let mut m: serde_json::Value = fs::read_to_string(&p)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(serde_json::json!({}));
    m[db_storage] = serde_json::json!(key_hex);
    if let Some(dir) = p.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let _ = fs::write(&p, serde_json::to_string_pretty(&m).unwrap_or_default());
}

pub fn load_media_key(db_storage: &str) -> Option<String> {
    let p = media_keys_file();
    let m: serde_json::Value = fs::read_to_string(&p)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())?;
    m.get(db_storage)
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}

// ---------------- 已读状态（本地记录，不回写微信） ----------------

pub fn read_sessions_file() -> PathBuf {
    config_dir().join("read_sessions.json")
}

pub fn load_read_sessions() -> std::collections::HashSet<String> {
    fs::read_to_string(read_sessions_file())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn mark_read(session_id: &str) {
    let p = read_sessions_file();
    let mut set = load_read_sessions();
    if set.insert(session_id.to_string()) {
        if let Some(dir) = p.parent() {
            let _ = fs::create_dir_all(dir);
        }
        let _ = fs::write(&p, serde_json::to_string_pretty(&set).unwrap_or_default());
    }
}

pub fn mark_unread_if_new(session_id: &str, last_time: i64) -> bool {
    // 简单策略：本地只记录「已读到的 last_time」，若 session 的 last_timestamp > 记录则算未读
    let p = read_sessions_file();
    let m: std::collections::HashMap<String, i64> = fs::read_to_string(&p)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    match m.get(session_id) {
        Some(&t) => last_time > t,
        None => true,
    }
}

/// 由解密目录反查 db_storage（decrypted/<账号名>/ → 配置里匹配）
pub fn db_storage_for_dec(dec_dir: &Path) -> Option<PathBuf> {
    let acc = dec_dir.file_name()?.to_string_lossy().to_string();
    let cfg = load();
    if cfg.db_storage.contains(&acc) && !cfg.db_storage.is_empty() {
        return Some(PathBuf::from(cfg.db_storage));
    }
    // 扫 xwechat_files 结构
    for d in b'C'..=b'Z' {
        let root = PathBuf::from(format!("{}:\\", d as char));
        if !root.exists() {
            continue;
        }
        for sub in ["xwechat_files", "Documents\\xwechat_files"] {
            let p = root.join(sub).join(&acc).join("db_storage");
            if p.exists() {
                return Some(p);
            }
        }
        if let Ok(rd) = fs::read_dir(&root) {
            for e in rd.flatten().take(60) {
                let p = e.path().join("xwechat_files").join(&acc).join("db_storage");
                if p.exists() {
                    return Some(p);
                }
            }
        }
    }
    None
}
