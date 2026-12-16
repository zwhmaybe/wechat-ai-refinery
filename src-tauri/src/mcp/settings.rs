use std::path::Path;

use serde::{Deserialize, Serialize};
use windows::Win32::{
    Foundation::{LocalFree, HLOCAL},
    Security::Cryptography::{
        CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    },
};

#[derive(Clone, Serialize, Deserialize, PartialEq)]
pub(crate) struct Options {
    pub enabled: bool,
    pub port: u16,
    pub origins: Vec<String>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            enabled: false,
            port: 17861,
            origins: Vec::new(),
        }
    }
}

impl Options {
    pub fn validate(mut self) -> Result<Self, String> {
        if self.port < 1024 {
            return Err("端口应在 1024 到 65535 之间".into());
        }
        if self.origins.len() > 32 {
            return Err("最多添加 32 个网页来源".into());
        }
        let mut allowed = Vec::new();
        for (i, entry) in self.origins.iter().enumerate() {
            let value = entry.trim();
            if value.is_empty() {
                continue;
            }
            let error = format!(
                "第 {} 行来源无效。请填写 HTTPS 来源或本机 HTTP 来源，不带路径、通配符或登录信息。",
                i + 1
            );
            let url = reqwest::Url::parse(value).map_err(|_| error.clone())?;
            let local = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
            let authority = value
                .split_once("://")
                .map(|(_, rest)| rest.strip_suffix('/').unwrap_or(rest));
            if !(url.scheme() == "https" || (url.scheme() == "http" && local))
                || !url.has_host()
                || url.port() == Some(0)
                || authority.is_none_or(|s| {
                    s.is_empty()
                        || s.contains(['*', '@', '/', '\\', '?', '#'])
                        || s.contains(char::is_whitespace)
                })
            {
                return Err(error);
            }
            let origin = url.origin().ascii_serialization();
            if !allowed.contains(&origin) {
                allowed.push(origin);
            }
        }
        self.origins = allowed;
        Ok(self)
    }
}

#[derive(Serialize, Deserialize)]
struct Saved {
    #[serde(flatten)]
    options: Options,
    protected_token: String,
}

pub fn new_token() -> Result<String, String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|_| "生成访问令牌失败")?;
    Ok(hex::encode(bytes))
}

// DPAPI 使用当前 Windows 账户。输出缓冲区由系统分配，复制后用 LocalFree 释放。
fn dpapi(data: &[u8], protect: bool) -> windows::core::Result<Vec<u8>> {
    let input = CRYPT_INTEGER_BLOB {
        cbData: data.len() as u32,
        pbData: data.as_ptr().cast_mut(),
    };
    let mut out = CRYPT_INTEGER_BLOB::default();
    unsafe {
        if protect {
            CryptProtectData(
                &input,
                None,
                None,
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )?;
        } else {
            CryptUnprotectData(
                &input,
                None,
                None,
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )?;
        }
        let bytes = if out.cbData == 0 {
            Vec::new()
        } else {
            std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec()
        };
        let _ = LocalFree(Some(HLOCAL(out.pbData.cast())));
        Ok(bytes)
    }
}

pub fn read(path: &Path) -> Result<Option<(Options, String)>, String> {
    let contents = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("读取 MCP 设置失败：{e}")),
    };
    let saved: Saved = serde_json::from_slice(&contents).map_err(|_| "MCP 设置损坏，请重新保存")?;
    let err = "原令牌不可用，请重新保存 MCP 设置并复制新令牌";
    let bytes = hex::decode(saved.protected_token).map_err(|_| err)?;
    let token = String::from_utf8(dpapi(&bytes, false).map_err(|_| err)?).map_err(|_| err)?;
    if token.len() != 64 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(err.into());
    }
    Ok(Some((saved.options.validate()?, token)))
}

pub fn save(path: &Path, options: &Options, token: &str) -> Result<(), String> {
    let protected = dpapi(token.as_bytes(), true).map_err(|_| "Windows 保护令牌失败")?;
    let data = Saved {
        options: options.clone(),
        protected_token: hex::encode(protected),
    };
    let write = || -> anyhow::Result<()> {
        let dir = path
            .parent()
            .ok_or_else(|| anyhow::anyhow!("配置目录无效"))?;
        std::fs::create_dir_all(dir)?;
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        serde_json::to_writer_pretty(&mut tmp, &data)?;
        tmp.as_file().sync_all()?;
        tmp.persist(path)?;
        Ok(())
    };
    write().map_err(|e| format!("保存 MCP 设置失败：{e}"))
}
