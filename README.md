# 微信 AI 提炼（Tauri + Rust）

本地微信聊天记录 → 结构化提炼的 Windows 桌面客户端。所有解密、解析、订单清洗都在本机完成；只有 AI 提炼这一步会把选中的内容发送到你配置的供应商。

## 功能

### 微信数据读取

- **版本检测**：读运行中微信的 `Weixin.dll` 路径确定版本。与本程序实测基线一致的版本标记「已验证」；同大版本的其他小版本标记「未验证」并提示换基线版本。
- **路径识别**：注册表 `FileSavePath` → 文档目录 → 全盘 `xwechat_files` → **全盘直搜 `db_storage` 目录**（4 级兜底，多核并行，约 4 秒）。识别不到时设置页「诊断路径」会列出所有候选与各自状态。
- **密钥获取**：内存扫描。枚举 `Weixin.exe` 可读内存，每 32 字节候选用各库的 salt 做 `PBKDF2-HMAC-SHA512(enc_key, salt^0x3a, 2)` + 页 HMAC 验真。候选预筛 `distinct>=28 && max_same<=4`，240MB 私有堆约 11 秒（多核）。
- **全库解密**：AES-256-CBC / page 4096 / reserve 80。contact / message / session / media 等全部库。
- **消息解析**：遍历 `message_*.db` 与 `biz_message_*.db` 全部分库；zstd 压缩体解压、发送者映射、卡片/位置/合并转发/系统消息解析。私聊、群聊、公众号都能读。

### 附件与多模态

表格、PDF、图片、语音都参与分析：

| 类型 | 处理方式 |
|---|---|
| xls / xlsx | `calamine` 读单元格，多 sheet 分别输出 |
| pdf | `pdf-extract` 抽正文 |
| docx / txt | Office XML 与纯文本解码 |
| 图片 | 解密 `.dat` 原图（或退回首图）→ 多模态送 AI（OpenAI `image_url` / Anthropic `image` 块） |
| 视频 | 取封面帧送多模态 |
| 语音 | SILK 解码（pilk）→ `/audio/transcriptions` 转写后并入上下文 |

附件、图片、语音都取**最新的** N 个（会话很长时最新的采购单才是本次订单）。

### AI 提炼

- 供应商完全自定义（OpenAI 兼容 / Anthropic），可保存多个、支持额外请求头、拉取模型列表、连接测试
- 提炼结果按来源分版展示，可逐版复制
- 图片多模态解析失败自动退回纯文本；JSON 解析用括号配平扫描，容忍模型在 JSON 后附解读文字

### 订单助手

从微信聊天里识别采购/下单需求并清洗成结构化明细，人工确认后才入账。

- **触发关键词**命中才送 AI（省 token、防闲聊误判）
- AI 先判 `is_order`：真订单进「待确认」，非订单/解析失败进「已过滤」（带理由）
- 明细表最后一列是**原文件出处**（聊天时间 / 附件文件名 / 图片时间），每行可溯源
- **一次分析 = 一个版本**，重新生成会快照旧版，可切换查看历史
- 抓取服务状态机：启动 → 启动中 → 运行中 → 关闭中 → 已停止
- 清洗模型可单独指定（如 `speed` 这类无推理链模型比带 reasoning 的快一倍）

### 其他

- 新消息实时监听（源库 mtime 变化即增量解密）
- 应用锁（PIN）
- MCP 外部调用（见下节）

## MCP 外部调用

设置页直接管理 MCP 服务，与 AI 供应商、提示词集中在一起。

1. 在「AI 供应商」里选好当前供应商并保存提炼提示词，点「启动服务」。默认关闭；开启后随应用启动，最小化时保持运行，退出后停止。只监听本机。
2. **其他应用**用支持 Streamable HTTP 的 MCP 客户端。点「复制 MCP 配置」得到含令牌的 `mcpServers` JSON；手动填 `http://127.0.0.1:17861/mcp` 并加 `Authorization: Bearer <令牌>`。
3. **网页**在桌面端添加 `location.origin`（每行一个，如 `https://work.example.com`）。留空时禁止浏览器跨域调用。
4. **共享提炼结果**时在结果旁点「共享结果」，仅保留该次文本快照。

| MCP 工具 | HTTP 接口 | 用法 |
| --- | --- | --- |
| `get_status` | `GET /api/status` | 查看 `provider_ready` 和 `result_shared`，不调用模型 |
| `refine_text` | `POST /api/refine` | JSON 参数 `text` 必填，最多 120000 字；可选 `extra_prompt` 最多 2000 字 |
| `get_shared_result` | `GET /api/result` | 读取当前共享结果，无共享时 404 |

令牌由 Windows 当前账户加密保护，存于 `%APPDATA%\wechat-ai-refinery\mcp.json`。别把令牌写进网页源码、URL 或公共仓库。令牌持有者可以消耗当前供应商的额度并读取主动共享的结果。

```js
async function refine(text, token) {
  const response = await fetch('http://127.0.0.1:17861/api/refine', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', Authorization: `Bearer ${token}` },
    body: JSON.stringify({ text, extra_prompt: '只列出负责人和截止日期' })
  });
  const data = await response.json();
  if (!response.ok) throw new Error(data.error || `HTTP ${response.status}`);
  return data.text;
}
```

## 构建

```bash
npm install
npm run tauri dev      # 开发
npm run tauri build    # 打包（生成 NSIS 安装包）
```

### Windows 构建注意

- 本机 Rust 用 `stable-x86_64-pc-windows-msvc`（VS 2022 Build Tools）
- 若用 `stable-x86_64-pc-windows-gnu`：`crate-type` 去掉 `cdylib` 改为 `["rlib"]`，否则链接报 `export ordinal too large`
- 仓库自带 `build_msvc.bat`（自动 vcvars + 指定 toolchain）：

```bat
build_msvc.bat tauri build
```

## 目录

- 配置：`%APPDATA%\wechat-ai-refinery\config.json`
- 密钥缓存：`%APPDATA%\wechat-ai-refinery\keys.json`
- 解密库：`%APPDATA%\wechat-ai-refinery\decrypted\<账号>\*.db`
- 订单库：`%APPDATA%\wechat-ai-refinery\orders.db`
- 日志：`%APPDATA%\wechat-ai-refinery\logs\app.log`

## 已知限制

- 仅 Windows（进程内存读取 + 微信 PC 端）
- **密钥只在微信登录后的短暂窗口期留在内存**。微信跑久了密钥会被清理，此时扫描不到属正常——重启微信 → 扫码登录 → 立刻点「加载」。
- 微信版本必须与实测基线接近。同大版本的其他小版本路径结构、库格式可能不同，识别不到路径或抓不到密钥多半是这个原因。
- Hook 抓取通道已弃用（实测在 4.2.1.53 上特征定位到的函数在登录窗口期也不被调用），只保留内存扫描。

## 免责声明

本工具仅用于处理**你自己账号**的本地聊天数据。使用前请确认你有权访问这些数据，并遵守当地法律法规与你所在平台的服务条款。作者不对使用者的行为负责。