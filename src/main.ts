import { invoke, convertFileSrc } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { message as dialogMessage, confirm as dialogConfirm, open as dialogOpen } from "@tauri-apps/plugin-dialog";
import { appendTextWithEmoji, emojiUrl } from "./emoji";
import { initMcp } from "./mcp";
import logoSm from "./assets/logo-64.png";
import logoLg from "./assets/logo-128.png";
import { addFileActions, addAttachmentPreview, closeAttachmentPreview, type ContextItem } from "./attachment-preview";

interface Account { wxid: string; db_storage: string; root: string; }
interface WechatRoot { path: string; accounts: Account[]; }
interface AccountBrief { wxid: string; dbStorage: string; }
let activeAccountPath = "";
let activeAccountPoll = 0;
let accountChosenManually = false;
let activeAccountPollBusy = false;
interface AccountInfo {
  dbStorage: string;
  nickname?: string | null;
  alias?: string | null;
  wxid?: string | null;
  avatar?: string | null;
  /** ready=读库成功 cached=本地缓存 pending=待解析 */
  state: string;
  elapsedMs?: number;
}
interface VersionCheck { version: string | null; supported: boolean; verified: boolean; message: string; download_url?: string | null; }
interface Session {
  id: string; name: string; kind: string;
  last_msg: string; last_time: number; unread: number; msg_count: number;
}
interface Msg { local_id: number; media_length?: number | null; time: string; ts: number; sender: string; kind: string; body: string; file_name?: string | null; url?: string | null; raw_type?: number; parsed?: boolean; sticker_md5?: string | null; sticker_cdn?: string | null; }
interface Provider {
  id: string; name: string; protocol: string; base_url: string;
  api_key: string; model: string; temperature: number; max_tokens: number;
  extra_headers: string[][];
}
interface AppConfig {
  providers: Provider[]; active_provider: string; db_storage: string;
  decrypted_dir: string; refine_prompt: string; log_level?: string; wechat_storage_path?: string;
  transcription_model?: string; transcription_provider?: string;
}
interface PrepareResult {
  out_dir: string; sessions: Session[]; keys_source: string;
  total: number; found: number; missing: string[];
}

let cfg: AppConfig | null = null;
let sessions: Session[] = [];
let selected: Session | null = null;
let decDir = "";
/** 当前选中的微信 db_storage 路径（由账号下拉 / 自动识别维护，不再暴露输入框） */
let dbPath = "";
let avatarMap: Record<string, string> = {};
let currentMsgs: Msg[] = [];
// 媒体内存缓存：localId -> dataURL，避免重复 invoke（卡顿主因）
const mediaCache = new Map<number, string>();
// 贴纸路径缓存：md5 -> asset URL（后端已落盘，重复 invoke 无意义）
const stickerCache = new Map<string, string>();

// ---------- 会话置顶 / 隐藏 / 删除（只影响本客户端，不动微信数据）----------
interface SessionPrefs {
  /** 置顶的会话：固定排在列表最上方 */
  pinned: string[];
  /** 隐藏的会话：还留在列表里但默认不显示，可从「已隐藏」恢复 */
  hidden: string[];
  /** 删除的会话：从列表里移除（仅本客户端；微信数据不动），带恢复入口 */
  removed: string[];
}
const PREFS_KEY = "wechat-refinery-session-prefs";
let sessionPrefs: Record<string, SessionPrefs> = {};
let showHidden = false;

function loadSessionPrefs() {
  try {
    sessionPrefs = JSON.parse(localStorage.getItem(PREFS_KEY) || "{}") || {};
  } catch {
    sessionPrefs = {};
  }
}
function saveSessionPrefs() {
  try {
    localStorage.setItem(PREFS_KEY, JSON.stringify(sessionPrefs));
  } catch {
    /* localStorage 不可用时忽略 */
  }
}
function prefsFor(dbStorage: string): SessionPrefs {
  if (!sessionPrefs[dbStorage]) sessionPrefs[dbStorage] = { pinned: [], hidden: [], removed: [] };
  const p = sessionPrefs[dbStorage];
  p.pinned ||= [];
  p.hidden ||= [];
  p.removed ||= [];
  return p;
}
function pinSession(id: string) {
  const p = prefsFor(dbPath);
  if (!p.pinned.includes(id)) p.pinned.push(id);
  saveSessionPrefs();
}
function unpinSession(id: string) {
  const p = prefsFor(dbPath);
  p.pinned = p.pinned.filter((x) => x !== id);
  saveSessionPrefs();
}
function hideSession(id: string) {
  const p = prefsFor(dbPath);
  if (!p.hidden.includes(id)) p.hidden.push(id);
  p.removed = p.removed.filter((x) => x !== id);
  p.pinned = p.pinned.filter((x) => x !== id);
  saveSessionPrefs();
}
function removeSessionPref(id: string) {
  const p = prefsFor(dbPath);
  if (!p.removed.includes(id)) p.removed.push(id);
  p.hidden = p.hidden.filter((x) => x !== id);
  p.pinned = p.pinned.filter((x) => x !== id);
  saveSessionPrefs();
}
function unhideSession(id: string) {
  const p = prefsFor(dbPath);
  p.hidden = p.hidden.filter((x) => x !== id);
  p.removed = p.removed.filter((x) => x !== id);
  saveSessionPrefs();
}
// 图钉图标（lucide pin 路径，MIT）：列表置顶标记与右键菜单共用
const PIN_SVG = `<svg class="pin-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M12 17v5"/><path d="M9 10.76a2 2 0 0 1-1.11 1.79l-1.78.9A2 2 0 0 0 5 15.24V16a1 1 0 0 0 1 1h12a1 1 0 0 0 1-1v-.76a2 2 0 0 0-1.11-1.79l-1.78-.9A2 2 0 0 1 15 10.76V7a1 1 0 0 1 1-1 2 2 0 0 0 0-4H8a2 2 0 0 0 0 4 1 1 0 0 1 1 1z"/></svg>`;

// 媒体加载并发限制（ffmpeg 转码是重操作，不能并发几十个）
const MEDIA_CONCURRENCY = 3;
let mediaRunning = 0;
const mediaQueue: Array<() => void> = [];
function runLimited<T>(task: () => Promise<T>): Promise<T> {
  return new Promise<T>((resolve, reject) => {
    const run = () => {
      mediaRunning++;
      task()
        .then(resolve, reject)
        .finally(() => {
          mediaRunning--;
          const next = mediaQueue.shift();
          if (next) next();
        });
    };
    if (mediaRunning < MEDIA_CONCURRENCY) run();
    else mediaQueue.push(run);
  });
}
// 懒加载：只有进入视口的图片才请求后端
const lazyObserver = new IntersectionObserver(
  (entries) => {
    for (const ent of entries) {
      if (!ent.isIntersecting) continue;
      updateToLatestButton(
        $("msg-list").scrollHeight - $("msg-list").scrollTop - $("msg-list").clientHeight > 240
      );
      const img = ent.target as HTMLImageElement;
      const task = (img as any).__lazyTask as (() => Promise<string>) | undefined;
      if (task) {
        (img as any).__lazyTask = undefined;
        lazyObserver.unobserve(img);
        const applyPic = (img as any).__setPic as ((s: string) => void) | undefined;
        task()
          .then((src) => {
            applyPic?.(src);
          })
          .catch(() => {
            img.remove();
            const ph = document.createElement("div");
            ph.className = "img-placeholder";
            ph.textContent = "[图片] 未下载到本地";
            img.parentElement?.appendChild(ph);
          });
      }
    }
  },
  { root: null, rootMargin: "300px" }
);
// 分页渲染：一次渲染 80 条，滚到底再加载
const PAGE_SIZE = 80;

const $ = <T extends HTMLElement>(id: string) => document.getElementById(id) as T;
const newId = () => "p_" + Math.random().toString(36).slice(2, 10);
const esc = (s: string) => s.replace(/[&<>"]/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" }[c]!));

function fmtTime(ts: number) {
  if (!ts) return "";
  const d = new Date(ts * 1000);
  const now = new Date();
  if (d.toDateString() === now.toDateString()) {
    return `${String(d.getHours()).padStart(2, "0")}:${String(d.getMinutes()).padStart(2, "0")}`;
  }
  return `${String(d.getMonth() + 1).padStart(2, "0")}-${String(d.getDate()).padStart(2, "0")}`;
}

// ---------- tab ----------
document.querySelectorAll<HTMLButtonElement>(".tab").forEach((btn) => {
  btn.addEventListener("click", () => {
    document.querySelectorAll(".tab").forEach((b) => b.classList.remove("active"));
    btn.classList.add("active");
    const tab = btn.dataset.tab!;
    $("tab-main").classList.toggle("hidden", tab !== "main");
    $("tab-settings").classList.toggle("hidden", tab !== "settings");
    if (tab === "settings") {
      void refreshLogInfo();
      void refreshWechatStoragePath();
      void refreshTranscriptionProbe();
      void refreshLockStatus();
      void renderVersionOverview();
    }
  });
});

// ---------- 版本 ----------
async function checkVersion(silent = false): Promise<boolean> {
  const el = $("version-badge");
  try {
    const vc = await invoke<VersionCheck>("check_wechat_version");
    if (vc.version) {
      el.textContent = `微信 ${vc.version}` + (vc.verified ? " · 已验证" : vc.supported ? " · 未验证" : " · 不支持");
      el.className = "badge " + (vc.verified ? "ok" : vc.supported ? "warn" : "err");
    } else {
      el.textContent = "微信版本未知";
      el.className = "badge warn";
    }
    // 统一入口：不支持 / 未验证都给「下载支持版本 / 继续」两个选择
    if ((!vc.supported || !vc.verified) && !silent) {
      const url = vc.download_url || "https://pc.weixin.qq.com/";
      const base = "4.2.1.52"; // 与后端 SUPPORTED_VERSION 对齐
      const cur = vc.version || "未知";
      const head = vc.supported
        ? `微信 ${cur} 未验证（实测基线 ${base}）`
        : `微信 ${cur} 不在支持范围（仅 4.0~4.2.x）`;
      const text =
        `${head}\n\n` +
        `同大版本的其他小版本，路径结构与库格式可能不同 —— 识别不到路径、抓不到密钥多半是这个原因。\n\n` +
        `· 「下载支持版本」打开官网下载页，装 ${base} 后重新登录微信\n` +
        `· 「继续」用当前版本硬试\n\n` +
        `下载页：${url}`;
      const go = await dialogConfirm(text, {
        title: vc.supported ? "版本未验证（建议换基线版本）" : "版本不支持",
        kind: vc.supported ? "warning" : "error",
        okLabel: "下载支持版本",
        cancelLabel: "继续尝试",
      });
      if (go) {
        try { await invoke("open_url", { url }); } catch { window.open(url); }
      }
      return vc.supported ? !go : false;
    }
    return true;
  } catch {
    el.textContent = "版本检测失败";
    el.className = "badge warn";
    return true;
  }
}

// ---------- 账号识别 / 昵称 / 头像 ----------
let accounts: AccountBrief[] = [];
const accountInfoMap = new Map<string, AccountInfo>();
let versionChecked = false;
let loadGeneration = 0;

/** 头像 base64 → data URL（head_image.db 里是明文 jpeg/png） */
function avatarDataUrl(b64: string) {
  const mime = b64.startsWith("iVBOR")
    ? "image/png"
    : b64.startsWith("R0lGOD")
    ? "image/gif"
    : b64.startsWith("UklGR")
    ? "image/webp"
    : "image/jpeg";
  return `data:${mime};base64,${b64}`;
}

/** 账号展示名：优先微信昵称；未解析时用目录名去掉 4 位十六进制后缀（即微信号 / wxid） */
function accountDisplayName(a: AccountBrief) {
  const info = accountInfoMap.get(a.dbStorage);
  if (info?.nickname) return info.nickname;
  return a.wxid.replace(/_[0-9a-f]{4}$/i, "");
}

function accountSubText(a: AccountBrief) {
  const info = accountInfoMap.get(a.dbStorage);
  return (a.dbStorage === activeAccountPath ? "当前登录 · " : "") + (info?.alias || info?.wxid || a.wxid);
}

function accountAvatarHtml(info: AccountInfo | undefined, name: string, cls = "acc-avatar") {
  if (info?.avatar) return `<img class="${cls}" src="${avatarDataUrl(info.avatar)}" alt="" />`;
  return `<span class="${cls} avatar-fallback">${esc((name || "?").slice(0, 1).toUpperCase())}</span>`;
}

function renderSessionSkeleton(n = 4) {
  const widths = ["w70", "w60", "w75", "w55", "w65", "w72"];
  const widths2 = ["w45", "w40", "w50", "w35", "w48", "w42"];
  $("session-list").innerHTML = Array.from({ length: n })
    .map(
      (_, i) => `<div class="skeleton-row"><i class="sk-avatar"></i><div class="sk-lines">
        <i class="sk-line ${widths[i % widths.length]}"></i><i class="sk-line ${widths2[i % widths2.length]}"></i>
      </div></div>`
    )
    .join("");
}

function renderAccountPicker() {
  const cur = accounts.find((a) => a.dbStorage === dbPath) || accounts[0];
  const nameEl = $("acc-name");
  const subEl = $("acc-sub");
  const avEl = $("acc-avatar");
  const menu = $("account-menu");
  if (!cur) {
    nameEl.textContent = "正在识别微信账号";
    nameEl.classList.add("is-pending");
    subEl.textContent = "检查本机登录记录…";
    avEl.className = "acc-avatar skeleton";
    avEl.innerHTML = "";
    menu.innerHTML = "";
    return;
  }
  const info = accountInfoMap.get(cur.dbStorage);
  const name = accountDisplayName(cur);
  const pending = !info?.nickname;
  nameEl.textContent = pending ? "正在读取微信昵称…" : name;
  nameEl.classList.toggle("is-pending", pending);
  subEl.textContent = accountSubText(cur);
  if (info?.avatar) {
    avEl.className = "acc-avatar";
    avEl.innerHTML = `<img src="${avatarDataUrl(info.avatar)}" alt="" />`;
  } else if (pending) {
    avEl.className = "acc-avatar skeleton";
    avEl.innerHTML = "";
  } else {
    avEl.className = "acc-avatar avatar-fallback";
    avEl.textContent = name.slice(0, 1).toUpperCase();
  }

  // 每个账号一层：头像 + 昵称 + wxid/微信号，昵称未到时显示占位
  menu.innerHTML = accounts
    .map((a, idx) => {
      const inf = accountInfoMap.get(a.dbStorage);
      const nm = accountDisplayName(a);
      const isPending = !inf?.nickname;
      const active = a.dbStorage === dbPath;
      return `<button type="button" class="acc-item${active ? " active" : ""}" data-idx="${idx}" role="option" aria-selected="${active}">
        ${accountAvatarHtml(inf, nm, "acc-avatar acc-item-avatar")}
        <span class="acc-item-text">
          <span class="acc-item-name${isPending ? " is-pending" : ""}">${isPending ? "正在读取昵称…" : esc(nm)}</span>
          <span class="acc-item-sub">${esc(accountSubText(a))}</span>
        </span>
        <svg class="acc-check" width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="3" stroke-linecap="round" stroke-linejoin="round"><path d="M20 6L9 17l-5-5"/></svg>
      </button>`;
    })
    .join("");
}

function closeAccountMenu() {
  $("account-menu").classList.add("hidden");
  $("account-picker").classList.remove("open");
  $("account-trigger").setAttribute("aria-expanded", "false");
}

$("account-trigger").addEventListener("click", (e) => {
  e.stopPropagation();
  if (!accounts.length) return;
  const menu = $("account-menu");
  if (menu.classList.contains("hidden")) {
    menu.classList.remove("hidden");
    $("account-picker").classList.add("open");
    $("account-trigger").setAttribute("aria-expanded", "true");
  } else {
    closeAccountMenu();
  }
});
$("account-menu").addEventListener("click", (e) => {
  e.stopPropagation();
  const btn = (e.target as HTMLElement).closest<HTMLElement>(".acc-item");
  if (!btn) return;
  const idx = Number(btn.dataset.idx);
  const a = accounts[idx];
  if (!a) return;
  accountChosenManually = true;
  closeAccountMenu();
  if (a.dbStorage === dbPath) return;
  selectAccount(a.dbStorage);
});
document.addEventListener("click", () => closeAccountMenu());

/** 切换账号：清空旧状态，并用代际号让在飞的旧请求失效 */
function selectAccount(dbStorage: string) {
  loadGeneration++;
  dbPath = dbStorage;
  decDir = "";
  sessions = [];
  selected = null;
  currentMsgs = [];
  avatarMap = {};
  lastMaxTs = 0;
  unreadMap = {};
  knownLastTime = {};
  showHidden = false;
  stopAutoRefresh();
  stopBackendWatch();
  renderAccountPicker();
  $<HTMLInputElement>("filter").value = "";
  $("chat-title").textContent = "选择一个会话";
  $("chat-sub").textContent = "";
  $("msg-list").innerHTML = `<div class="empty">左侧选择会话后显示消息</div>`;
  $("msg-count").textContent = "0 条";
  void load();
}

/** 解析账号昵称/头像：false=只读缓存（毫秒级），true=缺资料时后台扫一次内存 */
async function resolveAccountInfos(allowScan: boolean) {
  if (!accounts.length) return;
  try {
    const infos = await invoke<AccountInfo[]>("account_infos", { accounts, allowScan });
    for (const info of infos) accountInfoMap.set(info.dbStorage, info);
    renderAccountPicker();
  } catch {
    /* 昵称解析失败不影响主流程 */
  }
}

function startActiveAccountPoll() {
  window.clearInterval(activeAccountPoll);
  activeAccountPoll = window.setInterval(async () => {
    if (activeAccountPollBusy) return;
    activeAccountPollBusy = true;
    try {
      if (!accounts.length || !activeAccountPath) {
        const roots = await invoke<WechatRoot[]>("detect_wechat");
        const discovered = roots.flatMap((r) => r.accounts.map((a) => ({ wxid: a.wxid, dbStorage: a.db_storage })));
        const signature = (items: AccountBrief[]) => items.map((a) => a.dbStorage).sort().join("\n");
        if (signature(discovered) !== signature(accounts)) {
          accounts = discovered;
          void resolveAccountInfos(false);
        }
      }
      const snapshot = accounts;
      const active = await invoke<string | null>("detect_logged_in_account", {
        dbStorages: snapshot.map((a) => a.dbStorage),
      }) || "";
      if (snapshot !== accounts) return;
      const changed = active !== activeAccountPath;
      activeAccountPath = active;
      renderAccountPicker();
      if (changed && active && !accountChosenManually) selectAccount(active);
    } catch { /* 检测暂时失败，下轮重试 */ }
    finally { activeAccountPollBusy = false; }
  }, 15000);
}

async function autoDetect() {
  window.clearInterval(activeAccountPoll);
  activeAccountPath = "";
  renderSessionSkeleton(4);
  setLoadHint("正在查找微信账号…", false, true);
  try {
    const roots = await invoke<WechatRoot[]>("detect_wechat");
    accounts = roots.flatMap((r) => r.accounts.map((a) => ({ wxid: a.wxid, dbStorage: a.db_storage })));
    if (!accounts.length) {
      dbPath = "";
      decDir = "";
      sessions = [];
      selected = null;
      currentMsgs = [];
      $("chat-title").textContent = "选择一个会话";
      $("chat-sub").textContent = "";
      $("msg-list").innerHTML = `<div class="empty">未找到微信账号</div>`;
      $("msg-count").textContent = "0 条";
      setLoadHint("未找到微信数据目录，请在设置中检查微信存储路径", true);
      $("session-list").innerHTML = `<div class="empty">未找到微信账号</div>`;
      $("acc-name").textContent = "未识别到微信账号";
      $("acc-sub").textContent = "请确认微信已登录";
      $("acc-avatar").className = "acc-avatar skeleton";
      startActiveAccountPoll();
      return;
    }
    activeAccountPath = await invoke<string | null>("detect_logged_in_account", {
      dbStorages: accounts.map((a) => a.dbStorage),
    }).catch(() => null) || "";
    // 优先当前登录账号，其次保留上次选择，再回退首个历史账号。
    dbPath = activeAccountPath || (accounts.some((a) => a.dbStorage === dbPath) ? dbPath : accounts[0].dbStorage);
    renderAccountPicker();
    startActiveAccountPoll();
    setLoadHint(`识别到 ${accounts.length} 个微信账号，正在读取资料…`, false, true);
    // 第一轮：已解密库 + 本地缓存，毫秒级出昵称
    void resolveAccountInfos(false);
    if (accounts.length > 1) {
      // 多账号：缺资料的账号交给后端并行补扫，不阻塞首屏
      window.setTimeout(() => void resolveAccountInfos(true), 1500);
    }
  } catch (e) {
    setLoadHint("识别失败：" + e, true);
    $("session-list").innerHTML = `<div class="empty">识别失败</div>`;
  }
}

// ---------- 加载会话 ----------
async function load() {
  const gen = ++loadGeneration;
  const db = dbPath.trim();
  if (!db) { setLoadHint("未识别到微信数据目录，请确认微信已登录后重启本程序", true); return; }
  renderSessionSkeleton(5);
  setLoadHint("正在解密消息库…（已缓存且未变更的库会跳过）", false, true);
  setProgressVisible(true);
  setProgressIndeterminate(true);
  try {
    if (!versionChecked) {
      if (!(await checkVersion())) return;
      versionChecked = true;
    }
    const res = await invoke<PrepareResult>("prepare", { dbStorage: db });
    if (gen !== loadGeneration) return; // 已切换到别的账号，丢弃旧结果
    decDir = res.out_dir;
    sessions = res.sessions;
    renderSessions();
    setProgressIndeterminate(false);
    const src = res.keys_source === "cache" ? "密钥缓存命中" : res.keys_source === "hook" ? "Hook 抓取" : res.keys_source === "scan" ? "本次扫描抓取" : "离线";
    setLoadHint(`${src} · ${res.found}/${res.total} 个库 · ${res.sessions.length} 个会话`, false);
    $("progress-bar").style.width = "100%";
    // 加载完成后收起状态区（进度条 + 摘要行），侧栏不留多余残行
    window.setTimeout(() => {
      if (gen !== loadGeneration) return;
      setProgressVisible(false);
      $("load-hint").className = "hint hidden";
      $("load-hint").innerHTML = "";
    }, 5000);
    if (cfg) { cfg.db_storage = db; cfg.decrypted_dir = decDir; await invoke("save_config", { cfg }); }
    // prepare 返回的会话摘要来自解密瞬间的库快照，可能还是空的；
    // 稍后再读一次补全（配合 autoRefresh 形成兜底）
    window.setTimeout(async () => {
      if (gen !== loadGeneration || !decDir) return;
      try {
        const fresh = await invoke<Session[]>("list_sessions", { decDir });
        if (gen === loadGeneration && fresh.length) {
          sessions = fresh;
          renderSessions();
        }
      } catch {
        /* 忽略：autoRefresh 还会再兜一次 */
      }
    }, 2500);
    // 后端实时监听：每 3 秒查源库变化，有新消息即推送事件
    void startBackendWatch(db);
    // 前端兜底轮询（15 秒一轮，窗口被节流时也能追上）
    startAutoRefresh(15000);
    // 启动微信媒体下载检测（6 秒一轮）
    startMediaWatch(6000);
    // prepare 已解密本账号的库，直接读昵称，不需要再扫内存
    void resolveAccountInfos(false);
    // 自动化/脚本化：WX_REFINERY_OPEN_SESSION 指定的会话自动打开
    try {
      const hint = await invoke<string | null>("open_session_hint");
      if (hint && gen === loadGeneration) {
        const target = sessions.find((s) => s.id === hint) ||
          sessions.find((s) => hint.startsWith("~") ? true : s.name.includes(hint));
        if (target) void selectSession(target);
      }
    } catch { /* 无 hint 时忽略 */ }
    // 头像
    try {
      const avatars = await invoke<Record<string, string>>("get_avatars", {
        decDir,
        usernames: sessions.map((x) => x.id),
      });
      if (gen !== loadGeneration) return;
      avatarMap = avatars;
      renderSessions();
    } catch (e) { /* 头像失败不影响列表 */ }
  } catch (e) {
    setLoadHint(String(e), true);
    setProgressIndeterminate(false);
    $("progress-bar").style.width = "0";
    setProgressVisible(false);
  }
}

$("btn-reload").addEventListener("click", async () => {
  const btn = $<HTMLButtonElement>("btn-reload");
  if (btn.disabled) return;
  btn.disabled = true;
  const label = btn.textContent || "加载";
  btn.textContent = "加载中…";
  try {
    if (!accounts.length) await autoDetect();
    if (!dbPath) {
      setLoadHint("未识别到微信账号，请到「设置 → 微信存储路径」检查", true);
      return;
    }
    await load();
  } finally {
    btn.textContent = label;
    btn.disabled = false;
  }
});

function setLoadHint(t: string, err = false, busy = false) {
  const el = $("load-hint");
  el.className = "hint" + (err ? " err" : "");
  el.innerHTML = "";
  if (busy) {
    const sp = document.createElement("span");
    sp.className = "spinner";
    el.appendChild(sp);
  }
  const span = document.createElement("span");
  span.textContent = t;
  el.appendChild(span);
}

function setProgressVisible(visible: boolean) {
  $("load-progress").classList.toggle("hidden", !visible);
}

function setProgressIndeterminate(on: boolean) {
  $("progress-bar").classList.toggle("indeterminate", on);
  if (on) $("progress-bar").style.width = "0";
}

let unlisten: (() => void) | null = null;
async function ensureProgress() {
  if (unlisten) return;
  unlisten = await listen<any>("scan-progress", (ev) => {
    const p = ev.payload;
    if (p.phase === "decrypt") { $("progress-bar").style.width = "100%"; return; }
    // 收到真实进度后退出不确定动画
    $("progress-bar").classList.remove("indeterminate");
    const pct = p.total ? Math.round((p.done / p.total) * 100) : 0;
    $("progress-bar").style.width = pct + "%";
    if (p.phase === "hook") {
      setLoadHint(`Hook 抓取中 已命中 ${p.done || 0}/${p.total || 0} 个库`, false, true);
      return;
    }
    const mb = Math.round((p.done || 0) / 1048576);
    const tmb = Math.round((p.total || 0) / 1048576);
    setLoadHint(`扫描中 ${pct}%（${mb}/${tmb}MB）${p.phase === "fast" ? "· 快速轮" : p.phase === "full" ? "· 补扫轮" : ""}`, false, true);
  });
}

// ---------- 会话列表 ----------
function renderSessions() {
  const kw = $<HTMLInputElement>("filter").value.trim().toLowerCase();
  const list = $("session-list");
  list.innerHTML = "";
  const prefs = prefsFor(dbPath);
  const hiddenSet = new Set(prefs.hidden);
  const removedSet = new Set(prefs.removed);
  const pinnedSet = new Set(prefs.pinned);
  const filtered = sessions.filter((s) => {
    if (!showHidden && (hiddenSet.has(s.id) || removedSet.has(s.id))) return false;
    return !kw || s.name.toLowerCase().includes(kw) || s.id.includes(kw) || s.last_msg.toLowerCase().includes(kw);
  });
  // 置顶会话固定在最前；sort 是稳定排序，组内保持后端按最近消息的顺序
  filtered.sort((a, b) => Number(pinnedSet.has(b.id)) - Number(pinnedSet.has(a.id)));
  const hiddenCount = prefs.hidden.length + prefs.removed.length;
  if (!filtered.length) {
    list.innerHTML = `<div class="empty">没有匹配的会话</div>`;
    if (hiddenCount && !showHidden) {
      const btn = document.createElement("button");
      btn.className = "restore-hidden";
      btn.textContent = `显示已隐藏的 ${hiddenCount} 个会话`;
      btn.title = "也可以右键会话列表空白处 →「查看已隐藏的会话」";
      btn.addEventListener("click", () => openHiddenModal());
      list.appendChild(btn);
    }
    return;
  }
  for (const s of filtered) {
    const div = document.createElement("div");
    const isHidden = hiddenSet.has(s.id) || removedSet.has(s.id);
    const isPinned = pinnedSet.has(s.id);
    div.className = "session" + (selected?.id === s.id ? " active" : "") + (isHidden ? " session-dim" : "") + (isPinned ? " session-pinned" : "");
    const initial = (s.name || "?").slice(0, 1);
    const av = avatarMap[s.id];
    const avatarHtml = av
      ? `<img class="avatar" src="data:${av.startsWith("iVBOR") ? "image/png" : "image/jpeg"};base64,${av}" alt="" />`
      : `<div class="avatar">${esc(initial)}</div>`;
    const pinHtml = isPinned ? `<span class="pin-tag" title="已置顶">${PIN_SVG}</span>` : "";
    div.innerHTML = `
      ${avatarHtml}
      <div class="session-body">
        <div class="session-name">${pinHtml}${esc(s.name)}${isHidden ? ' <span class="hidden-tag">已隐藏</span>' : ""}</div>
        <div class="session-preview">${esc(s.last_msg || (s.msg_count > 0 ? `共 ${s.msg_count} 条消息` : "（无消息）"))}</div>
      </div>
      <div class="session-meta">
        ${unreadMap[s.id] > 0 ? `<span class="unread-badge" title="新消息">${unreadMap[s.id] > 99 ? "99+" : unreadMap[s.id]}</span>` : ""}
        <div class="session-time">${fmtTime(s.last_time)}</div>
      </div>`;
    div.addEventListener("click", () => selectSession(s));
    div.addEventListener("contextmenu", (ev) => {
      ev.preventDefault();
      openSessionMenu(ev.clientX, ev.clientY, s, isHidden);
    });
    list.appendChild(div);
  }
  if (hiddenCount && !showHidden) {
    const btn = document.createElement("button");
    btn.className = "restore-hidden";
    btn.textContent = `显示已隐藏的 ${hiddenCount} 个会话`;
    btn.title = "也可以右键会话列表空白处 →「查看已隐藏的会话」";
    btn.addEventListener("click", () => openHiddenModal());
    list.appendChild(btn);
  }
}

// ---------- 会话右键菜单 ----------
let sessionMenuEl: HTMLElement | null = null;
function closeSessionMenu() {
  sessionMenuEl?.remove();
  sessionMenuEl = null;
}
/** 先按鼠标位置摆放，再按实际尺寸夹到视口内（右/下越界时回弹） */
function placeMenu(menu: HTMLElement, x: number, y: number) {
  const pad = 8;
  const rect = menu.getBoundingClientRect();
  const left = Math.max(pad, Math.min(x, window.innerWidth - pad - rect.width));
  const top = Math.max(pad, Math.min(y, window.innerHeight - pad - rect.height));
  menu.style.left = left + "px";
  menu.style.top = top + "px";
}
function openSessionMenu(x: number, y: number, s: Session, isHidden: boolean) {
  closeSessionMenu();
  const menu = document.createElement("div");
  menu.className = "ctx-menu";
  const item = (label: string, hint: string, danger: boolean, fn: () => void, icon?: string) => {
    const b = document.createElement("button");
    b.type = "button";
    b.className = "ctx-item" + (danger ? " danger" : "");
    b.innerHTML = `<span class="ctx-label">${icon ? `<span class="ctx-item-icon">${icon}</span>` : ""}${esc(label)}</span><span class="ctx-hint">${esc(hint)}</span>`;
    b.addEventListener("click", (e) => {
      e.stopPropagation();
      closeSessionMenu();
      fn();
    });
    menu.appendChild(b);
    return b;
  };
  const sep = () => {
    const d = document.createElement("div");
    d.className = "ctx-sep";
    menu.appendChild(d);
  };

  const pinned = prefsFor(dbPath).pinned.includes(s.id);
  const head = document.createElement("div");
  head.className = "ctx-head";
  head.innerHTML = `<span class="ctx-head-name">${esc(s.name)}</span>${
    pinned ? `<span class="ctx-head-pin" title="已置顶">${PIN_SVG}</span>` : ""
  }`;
  menu.appendChild(head);

  item(pinned ? "取消置顶" : "置顶会话", pinned ? "恢复按最近消息排序" : "固定到列表最上方", false, () => {
    if (pinned) {
      unpinSession(s.id);
      toast("已取消置顶");
    } else {
      pinSession(s.id);
      toast(`已置顶「${s.name}」`);
    }
    renderSessions();
  }, PIN_SVG);

  if (isHidden) {
    item("取消隐藏", "重新显示在列表中", false, () => {
      unhideSession(s.id);
      renderSessions();
    });
  } else {
    item("隐藏此会话", "可随时恢复", false, () => {
      hideSession(s.id);
      if (selected?.id === s.id) {
        selected = null;
        $("chat-title").textContent = "选择一个会话";
        $("chat-sub").textContent = "";
        $("msg-list").innerHTML = `<div class="empty">左侧选择会话后显示消息</div>`;
      }
      renderSessions();
    });
    item("从列表删除", "仅本客户端移除", true, () => {
      removeSessionPref(s.id);
      if (selected?.id === s.id) {
        selected = null;
        $("chat-title").textContent = "选择一个会话";
        $("chat-sub").textContent = "";
        $("msg-list").innerHTML = `<div class="empty">左侧选择会话后显示消息</div>`;
      }
      renderSessions();
    });
  }
  sep();
  item("查看已隐藏的会话", `共 ${prefsFor(dbPath).hidden.length + prefsFor(dbPath).removed.length} 个，可恢复`, false, () => {
    openHiddenModal();
  });
  item("复制会话名", s.id, false, () => {
    void copyText(s.name);
    toast("已复制会话名");
  });

  menu.style.visibility = "hidden";
  menu.style.left = x + "px";
  menu.style.top = y + "px";
  document.body.appendChild(menu);
  placeMenu(menu, x, y);
  menu.style.visibility = "";
  sessionMenuEl = menu;
}
document.addEventListener("click", () => closeSessionMenu());
document.addEventListener("scroll", () => closeSessionMenu(), true);
document.addEventListener("keydown", (e) => {
  if (e.key === "Escape") closeSessionMenu();
});

// ---------- 已隐藏会话弹窗（右键 →「查看已隐藏的会话」） ----------
function openHiddenModal() {
  closeSessionMenu();
  renderHiddenModal();
  $("hidden-modal").classList.remove("hidden");
}
function closeHiddenModal() {
  $("hidden-modal").classList.add("hidden");
}
function renderHiddenModal() {
  const prefs = prefsFor(dbPath);
  const hiddenSet = new Set(prefs.hidden);
  const removedSet = new Set(prefs.removed);
  const items = sessions.filter((s) => hiddenSet.has(s.id) || removedSet.has(s.id));
  // 已隐藏但会话已不在列表里的（微信侧删除了），也列出来，允许清掉标记
  const known = new Set(sessions.map((s) => s.id));
  const orphans = [...hiddenSet, ...removedSet].filter((id) => !known.has(id));

  $("hidden-modal-count").textContent = items.length + orphans.length ? `（${items.length + orphans.length}）` : "";
  const list = $("hidden-modal-list");
  list.innerHTML = "";
  if (!items.length && !orphans.length) {
    list.innerHTML = `<div class="hidden-modal-empty">没有已隐藏的会话。<br/>在会话上右键 →「隐藏此会话」，就会出现在这里。</div>`;
    ($("hidden-modal-restore-all") as HTMLButtonElement).disabled = true;
    return;
  }
  ($("hidden-modal-restore-all") as HTMLButtonElement).disabled = false;
  const row = (name: string, sub: string, kind: string, onRestore: () => void) => {
    const item = document.createElement("div");
    item.className = "hidden-item";
    const initial = (name || "?").slice(0, 1);
    item.innerHTML = `
      <div class="avatar">${esc(initial)}</div>
      <div class="hidden-item-body">
        <div class="hidden-item-name">${esc(name)}</div>
        <div class="hidden-item-sub">${esc(sub)}</div>
      </div>
      <span class="hidden-item-kind">${esc(kind)}</span>
      <button type="button">恢复</button>`;
    item.querySelector("button")!.addEventListener("click", (e) => {
      e.stopPropagation();
      onRestore();
      renderHiddenModal();
      renderSessions();
    });
    list.appendChild(item);
  };
  for (const s of items) {
    const isRemoved = removedSet.has(s.id);
    row(s.name, s.last_msg || (s.msg_count > 0 ? `共 ${s.msg_count} 条消息` : "（无消息）"), isRemoved ? "已删除" : "已隐藏", () => {
      unhideSession(s.id);
      toast(`已恢复「${s.name}」`);
    });
  }
  for (const id of orphans) {
    row(id, "微信里已不存在该会话", "失效", () => {
      unhideSession(id);
      toast("已清除失效记录");
    });
  }
}
$("hidden-modal-close").addEventListener("click", closeHiddenModal);
$("hidden-modal-done").addEventListener("click", closeHiddenModal);
$("hidden-modal-restore-all").addEventListener("click", () => {
  const p = prefsFor(dbPath);
  const count = p.hidden.length + p.removed.length;
  p.hidden = [];
  p.removed = [];
  saveSessionPrefs();
  renderHiddenModal();
  renderSessions();
  toast(count ? `已恢复 ${count} 个会话` : "没有已隐藏的会话");
});
$("hidden-modal").addEventListener("click", (e) => {
  if (e.target === $("hidden-modal")) closeHiddenModal();
});
// 会话列表空白处右键 → 查看已隐藏
$("session-list").addEventListener("contextmenu", (e) => {
  const target = e.target as HTMLElement;
  if (target.closest(".session")) return; // 会话本体走自己的菜单
  e.preventDefault();
  openListMenu(e.clientX, e.clientY);
});
function openListMenu(x: number, y: number) {
  closeSessionMenu();
  const menu = document.createElement("div");
  menu.className = "ctx-menu";
  const prefs = prefsFor(dbPath);
  const count = prefs.hidden.length + prefs.removed.length;
  const b = document.createElement("button");
  b.type = "button";
  b.className = "ctx-item";
  b.innerHTML = `<span class="ctx-label">查看已隐藏的会话${count ? `（${count}）` : ""}</span><span class="ctx-hint">右键会话可隐藏，这里可恢复</span>`;
  b.addEventListener("click", (e) => {
    e.stopPropagation();
    openHiddenModal();
  });
  menu.appendChild(b);
  menu.style.visibility = "hidden";
  menu.style.left = x + "px";
  menu.style.top = y + "px";
  document.body.appendChild(menu);
  placeMenu(menu, x, y);
  menu.style.visibility = "";
  sessionMenuEl = menu;
}


// ---------- 缺失媒体清单 + 微信下载自动检测 ----------
interface MissingItem {
  localId: number;
  kind: string;
  time: string;
  sender: string;
  sizeHint: string;
  sizeBytes: number;
  hasCover: boolean;
  onlyThumb: boolean;
  detail: string;
}
interface MissingReport {
  sessionName: string;
  items: MissingItem[];
  imagesMissing: number;
  videosMissing: number;
  totallyMissing: number;
  thumbOnly: number;
  videoDir: string;
  attachDir: string;
}

let missingReport: MissingReport | null = null;
let mediaWatchTimer: number | null = null;
let baselineReady = false;

/** 收起面板 → 右下角悬浮标签（保留数据，点标签恢复） */
function closeMissingPanel() {
  document.getElementById("missing-panel")?.classList.add("hidden");
  updateMissingFab();
}

/** 展开面板 → 隐藏悬浮标签 */
function expandMissingPanel() {
  document.getElementById("missing-panel")?.classList.remove("hidden");
  document.getElementById("missing-fab")?.classList.add("hidden");
}

/** 依据当前报告刷新悬浮标签的数量角标 */
function updateMissingFab() {
  const fab = document.getElementById("missing-fab");
  const badge = document.getElementById("fab-badge");
  const panel = document.getElementById("missing-panel");
  if (!fab || !badge || !panel) return;
  if (!panel.classList.contains("hidden")) {
    fab.classList.add("hidden");
    return;
  }
  if (!missingReport || !missingReport.items.length) {
    fab.classList.add("hidden");
    return;
  }
  const total = missingReport.items.length;
  const hard = missingReport.totallyMissing || 0;
  badge.textContent = String(total);
  badge.classList.toggle("warn", hard > 0);
  fab.classList.remove("hidden");
  fab.title = hard
    ? `缺失媒体 ${total} 项（其中 ${hard} 项完全缺失）— 点击展开`
    : `缺失媒体 ${total} 项（均有缩略图/封面）— 点击展开`;
}

function renderMissingPanel(r: MissingReport) {
  missingReport = r;
  const sum = document.getElementById("mp-summary");
  const list = document.getElementById("mp-list");
  const title = document.getElementById("mp-title");
  if (!sum || !list || !title) return;
  title.textContent = `缺失媒体 · ${r.sessionName}`;
  const total = r.items.length;
  if (!total) {
    sum.textContent = "全部媒体已在本地下齐";
    sum.className = "mp-summary";
  } else {
    sum.innerHTML =
      `共 <b>${total}</b> 项 · ` +
      `<span class="mp-warn">完全缺失 ${r.totallyMissing}</span> · ` +
      `<span class="mp-dim">仅缩略图/封面 ${r.thumbOnly}</span>` +
      `（图片 ${r.imagesMissing} · 视频 ${r.videosMissing}）`;
    sum.className = "mp-summary";
  }
  list.innerHTML = "";
  if (!total) {
    list.innerHTML = `<div class="mp-empty">✓ 没有缺失的媒体</div>`;
    return;
  }
  for (const it of r.items) {
    const row = document.createElement("div");
    row.className = "mp-item";
    const isVideo = it.kind === "视频";
    row.innerHTML = `
      <span class="mp-icon">${isVideo ? "▶" : "🖼"}</span>
      <span class="mp-body">
        <div class="mp-line1">${esc(it.time)} · ${esc(it.sender)}${it.sizeHint ? " · " + esc(it.sizeHint) : ""}${
          it.onlyThumb
            ? ' · <span class="mp-dim">仅' + (isVideo ? "封面" : "缩略图") + "</span>"
            : it.hasCover
            ? ' · <span class="mp-dim">有封面</span>'
            : ' · <b class="mp-warn">完全缺失</b>'
        }</div>
        <div class="mp-line2">${esc(it.detail || it.kind)}</div>
      </span>
      <button class="mp-loc" title="打开微信该会话并复制时间">定位</button>`;
    const btn = row.querySelector(".mp-loc") as HTMLButtonElement;
    btn.addEventListener("click", async () => {
      // 先唤起微信（后端会临时占用剪贴板粘贴群名），完成后再把时间写回剪贴板
      btn.disabled = true;
      btn.textContent = "定位中…";
      try {
        const res = await locateInWechat(r.sessionName, it.time);
        if (res.ok) {
          await copyText(it.time);
          toast(
            `已唤起微信并搜索「${r.sessionName}」，已按 ${it.time} 搜出当天消息；` +
              `找 ${it.sender} 发的${isVideo ? "视频" : "图片"}，点开即可下载`
          );
          btn.textContent = "已定位";
        } else {
          await copyText(r.sessionName);
          toast(`未能自动跳转：${res.message}；会话名已复制，可在微信手动粘贴搜索`);
          btn.textContent = "重试";
        }
      } finally {
        btn.disabled = false;
        setTimeout(() => (btn.textContent = "定位"), 2600);
      }
    });
    list.appendChild(row);
  }
  updateMissingFab();
}

async function openMissingPanel() {
  if (!selected || !decDir) {
    toast("请先选择一个会话");
    return;
  }
  expandMissingPanel();
  const list = document.getElementById("mp-list");
  if (list) list.innerHTML = `<div class="mp-empty">扫描中…</div>`;
  try {
    const r = await invoke<MissingReport>("missing_media", {
      decDir,
      dbStorage: dbPath,
      groupId: selected.id,
    });
    renderMissingPanel(r);
  } catch (e) {
    if (list) list.innerHTML = `<div class="mp-empty">扫描失败：${esc(String(e))}</div>`;
  }
}

// ---------- 跨会话缺失总览 ----------
interface SessionMissing {
  sessionId: string;
  sessionName: string;
  kind: string;
  imagesMissing: number;
  videosMissing: number;
  totalBytes: number;
  totalHint: string;
  videosWithCover: number;
  totallyMissing: number;
  thumbOnly: number;
  items: MissingItem[];
}
interface AllMissingSummary {
  sessionsScanned: number;
  sessionsWithMissing: number;
  totalImagesMissing: number;
  totalVideosMissing: number;
  totalTotallyMissing: number;
  totalThumbOnly: number;
  totalBytes: number;
  totalHint: string;
  perSession: SessionMissing[];
}

let allMissingCache: AllMissingSummary | null = null;

function closeAllMissing() {
  document.getElementById("allmissing-overlay")?.classList.add("hidden");
}

function renderAllMissing(a: AllMissingSummary) {
  const list = document.getElementById("am-list");
  const sum = document.getElementById("am-summary");
  if (!list || !sum) return;
  sum.innerHTML =
    `扫描 ${a.sessionsScanned} 个会话 · ${a.sessionsWithMissing} 个有缺失 · ` +
    `完全缺失 <span class="mp-warn">${a.totalTotallyMissing}</span> 项 · ` +
    `仅缩略图/封面 <span class="mp-dim">${a.totalThumbOnly}</span> 项 · ` +
    `共 ${a.totalHint || "0B"}`;
  list.innerHTML = "";
  if (!a.perSession.length) {
    list.innerHTML = `<div class="am-empty">✓ 所有会话的媒体都已下载到本地</div>`;
    return;
  }
  for (const sm of a.perSession) {
    const row = document.createElement("div");
    row.className = "am-row";
    const head = document.createElement("div");
    head.className = "am-row-head";
    head.innerHTML = `
      <span class="am-expand">▶</span>
      <span class="am-name">${esc(sm.sessionName)}</span>
      <span class="am-badge${sm.totallyMissing ? " hard" : " soft"}">${
        sm.totallyMissing ? "完全缺失 " + sm.totallyMissing : "仅缩略图 " + sm.thumbOnly
      }</span>
      <span class="am-size">${esc(sm.totalHint)}</span>
      <button class="am-jump">跳转</button>`;
    const detail = document.createElement("div");
    detail.className = "am-detail";
    const show = sm.items.slice(0, 40);
    for (const it of show) {
      const d = document.createElement("div");
      d.className = "am-item";
      d.innerHTML = `
        <span class="am-item-kind">${esc(it.kind)}</span>
        <span class="am-item-id">#${it.localId}</span>
        <span class="am-item-size">${esc(it.sizeHint || "-")}</span>
        <span class="am-item-cover">${it.onlyThumb ? "仅" + (it.kind === "视频" ? "封面" : "缩略图") : '<b class="mp-warn">完全缺失</b>'}</span>`;
      detail.appendChild(d);
    }
    if (sm.items.length > show.length) {
      const more = document.createElement("div");
      more.className = "am-more";
      more.textContent = `…还有 ${sm.items.length - show.length} 项`;
      detail.appendChild(more);
    }
    head.addEventListener("click", (e) => {
      if ((e.target as HTMLElement).classList.contains("am-jump")) return;
      row.classList.toggle("open");
    });
    const jump = head.querySelector(".am-jump") as HTMLButtonElement;
    jump.addEventListener("click", (e) => {
      e.stopPropagation();
      void jumpToSession(sm);
    });
    row.append(head, detail);
    list.appendChild(row);
  }
}

/** 跳到该会话并打开缺失面板 */
async function jumpToSession(sm: SessionMissing) {
  const target = sessions.find((x) => x.id === sm.sessionId);
  if (!target) {
    toast("该会话已不在列表中（可能被隐藏）");
    return;
  }
  closeAllMissing();
  // 若被隐藏先取消隐藏
  const p = prefsFor(dbPath);
  if (p.hidden.includes(target.id) || p.removed.includes(target.id)) {
    unhideSession(target.id);
    showHidden = true;
  }
  await selectSession(target);
  await openMissingPanel();
}

async function openAllMissing() {
  const overlay = document.getElementById("allmissing-overlay");
  overlay?.classList.remove("hidden");
  const list = document.getElementById("am-list");
  const sum = document.getElementById("am-summary");
  if (sum) sum.textContent = "正在扫描全部会话…";
  if (list) list.innerHTML = `<div class="am-empty">扫描中，请稍候…</div>`;
  try {
    const a = await invoke<AllMissingSummary>("all_missing_media", {
      decDir,
      dbStorage: dbPath,
    });
    allMissingCache = a;
    renderAllMissing(a);
  } catch (e) {
    if (list) list.innerHTML = `<div class="am-empty">扫描失败：${esc(String(e))}</div>`;
  }
}

document.getElementById("btn-all-missing")?.addEventListener("click", () => void openAllMissing());
document.getElementById("am-close")?.addEventListener("click", closeAllMissing);
document.getElementById("allmissing-overlay")?.addEventListener("click", (e) => {
  if (e.target === document.getElementById("allmissing-overlay")) closeAllMissing();
});

document.getElementById("btn-missing")?.addEventListener("click", () => void openMissingPanel());
document.getElementById("mp-close")?.addEventListener("click", closeMissingPanel);
document.getElementById("missing-fab")?.addEventListener("click", () => void openMissingPanel());

/** 定时检测微信是否新下载了媒体；有新增就提示并刷新会话 */
async function pollNewMedia() {
  if (!decDir || !dbPath) return;
  try {
    const r = await invoke<any>("check_new_media", { decDir, dbStorage: dbPath });
    if (!baselineReady) {
      baselineReady = true;
      return; // 第一轮只建基线
    }
    if (r.newFiles > 0) {
      toast(`微信新下载了 ${r.newFiles} 个视频，已刷新`);
      setPrefetchBadge(`微信新下载 ${r.newFiles} 个视频`, 100);
      // 当前会话重载
      if (selected) {
        const keep = selected;
        await selectSessionSilent(keep);
      }
      if (missingReport && !document.getElementById("missing-panel")?.classList.contains("hidden")) {
        void openMissingPanel();
      }
    }
  } catch {
    /* 检测失败静默 */
  }
}

/** 重新加载当前会话（不重置滚动位置语义） */
async function selectSessionSilent(s: Session) {
  try {
    const refreshed = await invoke<Msg[]>("dump_group", { decDir, groupId: s.id });
    if (selected?.id !== s.id) return;
    currentMsgs = refreshed;
    renderMessages();
    scrollToLatest(false);
  } catch {
    /* 忽略 */
  }
}

function startMediaWatch(intervalMs = 6000) {
  if (mediaWatchTimer) window.clearInterval(mediaWatchTimer);
  mediaWatchTimer = window.setInterval(() => void pollNewMedia(), intervalMs);
}
function stopMediaWatch() {
  if (mediaWatchTimer) {
    window.clearInterval(mediaWatchTimer);
    mediaWatchTimer = null;
  }
}

// ---------- 会话媒体预取（异步，不阻塞 UI） ----------
let prefetchSeq = 0;
let prefetchUnlisten: (() => void) | null = null;

async function ensurePrefetchProgress() {
  if (prefetchUnlisten) return;
  prefetchUnlisten = await listen<any>("prefetch-progress", (ev) => {
    const p = ev.payload || {};
    if (p.phase === "stickers" && p.total > 0) {
      const pct = Math.round((p.done / p.total) * 100);
      setPrefetchBadge(`表情补齐 ${p.done}/${p.total}（新下 ${p.downloaded}，失败 ${p.failed}）`, pct);
    }
  });
}

function setPrefetchBadge(text: string, pct: number) {
  let el = document.getElementById("prefetch-badge");
  if (!el) {
    el = document.createElement("div");
    el.id = "prefetch-badge";
    el.className = "prefetch-badge";
    document.body.appendChild(el);
  }
  el.innerHTML = `<span class="pf-text"></span><span class="pf-bar"><i style="width:${pct}%"></i></span>`;
  (el.querySelector(".pf-text") as HTMLElement).textContent = text;
  el.classList.add("show");
  window.clearTimeout((el as any).__hide);
  (el as any).__hide = window.setTimeout(() => el && el.classList.remove("show"), 4200);
}

async function prefetchSessionMedia(s: Session) {
  const seq = ++prefetchSeq;
  try {
    await ensurePrefetchProgress();
    const r = await invoke<any>("prefetch_media", {
      dbStorage: dbPath,
      decDir,
      groupId: s.id,
    });
    if (seq !== prefetchSeq || selected?.id !== s.id) return; // 已切会话，丢弃
    const downloaded = r.stickersDownloaded || 0;
    const failed = r.stickersFailed || 0;
    const missImg = r.imagesMissing || 0;
    const missVid = r.videosMissing || 0;
    if (downloaded || failed) {
      setPrefetchBadge(`表情已补齐 ${downloaded} 个${failed ? `（${failed} 个失败）` : ""}`, 100);
      // 刷新当前视图中的贴纸
      if (downloaded) {
        for (const el of Array.from(document.querySelectorAll(".wx-sticker.loading"))) {
          (el as any).__lazyTask = (el as any).__lazyTask;
        }
      }
    }
    if (missImg || missVid) {
      setRefineStatus(
        `本会话有 ${missImg} 张图片、${missVid} 个视频未下载到本地（微信加密通道，第三方取不到）；` +
          `在微信里点开一次即会缓存，重新选择会话即可读取。`,
        false
      );
    }
    (window as any).__lastPrefetch = r;
  } catch {
    /* 预取失败不影响主流程 */
  }
}

// ---------- 消息 ----------
async function selectSession(s: Session) {
  // 切会话：旧缺失清单作废，收起面板并清掉悬浮标签（新会话要重新扫描才有数据）
  if (selected?.id !== s.id) {
    missingReport = null;
    document.getElementById("missing-panel")?.classList.add("hidden");
    document.getElementById("missing-fab")?.classList.add("hidden");
    // 打开会话即清掉它的未读提示
    if (unreadMap[s.id]) {
      delete unreadMap[s.id];
      syncTitle();
    }
  }
  selected = s;
  renderSessions();
  $("chat-title").textContent = s.name;
  $("chat-sub").textContent = `${s.msg_count} 条 · ${sessionKindLabel(s.kind)}`;
  resetAiPanel();
  const box = $("msg-list");
  box.innerHTML = `<div class="empty">加载中…</div>`;
  try {
    currentMsgs = await invoke<Msg[]>("dump_group", { decDir, groupId: s.id });
    renderMessages();
    scrollToLatest(false);
    // 后台异步预取该会话媒体（表情走 CDN 真下载；图/视频给出缺失清单），不阻塞界面
    void prefetchSessionMedia(s);
  } catch (e) {
    box.innerHTML = `<div class="empty">读取失败：${esc(String(e))}</div>`;
  }
}

let renderOffset = 0;
let renderShown: Msg[] = [];

function mimeOf(b64: string) {
  return b64.startsWith("iVBOR")
    ? "image/png"
    : b64.startsWith("/9j/")
    ? "image/jpeg"
    : b64.startsWith("R0lGOD")
    ? "image/gif"
    : b64.startsWith("UklGR")
    ? "image/webp"
    : "image/jpeg";
}


/** 按真实图片尺寸等比缩放到 maxW×maxH 以内（避免依赖 CSS max-height） */
function fitImage(img: HTMLImageElement, maxW = 420, maxH = 340) {
  const apply = () => {
    const w = img.naturalWidth || 0;
    const h = img.naturalHeight || 0;
    if (!w || !h) return;
    const scale = Math.min(1, maxW / w, maxH / h);
    // 用 important 写内联，确保任何 CSS 规则（含 !important）都覆盖不掉
    img.style.setProperty("width", Math.round(w * scale) + "px", "important");
    img.style.setProperty("height", Math.round(h * scale) + "px", "important");
    img.style.setProperty("max-width", "none", "important");
    img.style.setProperty("max-height", "none", "important");
    img.style.aspectRatio = "";
  };
  if (img.complete && img.naturalWidth) apply();
  img.addEventListener("load", apply, { once: true });
  // WebView2 下 data URI 的 load 有时不触发，兜底多试几次
  [0, 60, 200, 500].forEach((ms) => window.setTimeout(apply, ms));
}

/** 单条消息 DOM 构建 */
function buildMsgDiv(m: Msg, dbNow: string): HTMLElement {
  const div = document.createElement("div");
  const cls =
    m.kind === "系统" ? "sys"
      : m.kind === "图片" ? "pic"
      : m.kind === "表情" ? "emoji-msg"
      : m.kind === "位置" ? "loc-msg"
      : m.kind === "音视频通话" ? "call-msg"
      : m.parsed === false ? "unparsed"
      : "";
  div.className = "msg " + cls;

  const who = document.createElement("div");
  who.className = "who";
  const sender = /^(未知|id\d+)$/.test(m.sender || "") ? "" : m.sender;
  who.textContent = sender ? `${m.time} · ${sender}` : m.time;
  div.appendChild(who);

  // 每条消息一个复制按钮（点击复制该条正文）
  const copyBtn = document.createElement("button");
  copyBtn.className = "msg-copy";
  copyBtn.type = "button";
  copyBtn.textContent = "复制";
  copyBtn.title = "复制这条消息";
  copyBtn.addEventListener("click", async (e) => {
    e.stopPropagation();
    const txt = (m.body || "").trim() || m.file_name || `[${m.kind}]`;
    if (!(await copyText(txt))) {
      toast("复制失败");
      return;
    }
    copyBtn.textContent = "已复制";
    copyBtn.classList.add("copied");
    setTimeout(() => {
      copyBtn.textContent = "复制";
      copyBtn.classList.remove("copied");
    }, 1200);
  });
  who.appendChild(copyBtn);

  const bodyDiv = document.createElement("div");
  bodyDiv.className = "body";
  div.appendChild(bodyDiv);

  // 表情消息：优先显示真实贴纸（收藏/商店表情），内置文字表情回退到 emoji 图
  if (m.kind === "表情") {
    const name = /^\[表情\]\s*([^\s]+)/.exec(m.body || "")?.[1] ?? "";
    if (m.sticker_md5) {
      const sticker = document.createElement("div");
      sticker.className = "wx-sticker loading";
      sticker.title = "点击放大";
      bodyDiv.appendChild(sticker);
      const applySticker = (src: string) => {
        const probe = new Image();
        probe.onload = () => {
          const max = 180;
          const sc = Math.min(1, max / probe.naturalWidth, max / probe.naturalHeight);
          sticker.style.width = Math.round(probe.naturalWidth * sc) + "px";
          sticker.style.height = Math.round(probe.naturalHeight * sc) + "px";
          sticker.style.backgroundImage = `url(${src})`;
          sticker.classList.remove("loading");
          sticker.addEventListener("click", () => openImageViewer(src), { once: true });
        };
        probe.onerror = () => sticker.classList.remove("loading");
        probe.src = src;
      };
      (sticker as any).__lazyTask = () => {
        const hit = stickerCache.get(m.sticker_md5!);
        if (hit) {
          applySticker(hit);
          return Promise.resolve(hit);
        }
        return runLimited(() => invoke<any>("get_sticker", { md5: m.sticker_md5, cdn: m.sticker_cdn }))
          .then((r) => {
            // asset 协议直读落盘文件：GIF 由 WebView 流式解码，不占 JS 内存
            const src = convertFileSrc(r.path);
            stickerCache.set(m.sticker_md5!, src);
            applySticker(src);
            return src;
          })
          .catch(() => {
            // 下载失败：能对上内置表情就用内置图，否则显示占位
            sticker.remove();
            const builtin = emojiUrl(name);
            if (builtin) {
              const fb = document.createElement("img");
              fb.className = "wx-emoji wx-emoji-lg";
              fb.src = builtin;
              fb.alt = m.body || "[表情]";
              fb.title = `[${name}]`;
              bodyDiv.appendChild(fb);
            } else {
              const ph = document.createElement("div");
              ph.className = "emoji-sticker-ph";
              ph.title = m.sticker_md5 || "";
              ph.innerHTML =
                `<span class="emoji-sticker-icon">😀</span>` +
                `<span class="emoji-sticker-txt">表情未能下载（网络或地址失效）</span>`;
              bodyDiv.appendChild(ph);
            }
            return "";
          });
      };
      lazyObserver.observe(sticker);
      return div;
    }
    const url = emojiUrl(name);
    if (url) {
      const img = document.createElement("img");
      img.className = "wx-emoji wx-emoji-lg";
      img.src = url;
      img.alt = m.body || "[表情]";
      img.title = `[${name}]`;
      img.draggable = false;
      bodyDiv.appendChild(img);
    } else {
      // 收藏表情/商店表情：本地缓存尚未解密时给出可读提示
      const ph = document.createElement("div");
      ph.className = "emoji-sticker-ph";
      ph.innerHTML =
        `<span class="emoji-sticker-icon">😀</span>` +
        `<span class="emoji-sticker-txt">${esc(m.body || "[表情]")}</span>`;
      bodyDiv.appendChild(ph);
    }
    return div;
  }

  // 语音：导出原文件（SILK），能转 WAV 则内嵌播放
  if (m.kind === "语音") {
    const durMs = /(\d+)毫秒/.exec(m.body)?.[1];
    const durSec = durMs ? Math.round(parseInt(durMs) / 1000) : 0;
    bodyDiv.textContent = "";

    const wrap = document.createElement("div");
    wrap.className = "voice-wrap";
    bodyDiv.appendChild(wrap);

    const label = document.createElement("div");
    label.className = "voice-label";
    label.textContent = `🎤 语音 ${durSec}s`;
    wrap.appendChild(label);

    const bar = document.createElement("div");
    bar.className = "file-actions";
    const btnExport = document.createElement("button");
    btnExport.textContent = "导出原文件";
    const btnOpen = document.createElement("button");
    btnOpen.textContent = "打开";
    const btnReveal = document.createElement("button");
    btnReveal.textContent = "定位";
    const voiceDecDir = decDir;
    const voiceSessionId = selected!.id;
    const btnTranscribe = document.createElement("button");
    btnTranscribe.textContent = "转文字";
    const btnCopyTranscript = document.createElement("button");
    btnCopyTranscript.textContent = "复制文字";
    btnCopyTranscript.className = "hidden";
    bar.append(btnTranscribe, btnExport, btnOpen, btnReveal, btnCopyTranscript);
    wrap.appendChild(bar);
    const transcript = document.createElement("div");
    transcript.className = "voice-transcript hidden";
    transcript.setAttribute("role", "status");
    wrap.appendChild(transcript);
    let transcriptText = "";
    const showTranscript = (text: string) => {
      transcriptText = text;
      transcript.className = "voice-transcript";
      transcript.textContent = text;
      btnTranscribe.textContent = "已转文字";
      btnTranscribe.disabled = true;
      btnCopyTranscript.classList.remove("hidden");
    };
    btnCopyTranscript.addEventListener("click", async () => {
      if (await copyText(transcriptText)) toast("文字已复制");
    });
    btnTranscribe.addEventListener("click", async () => {
      btnTranscribe.disabled = true;
      btnTranscribe.textContent = "转换中…";
      transcript.className = "voice-transcript";
      transcript.textContent = "正在识别语音，请稍候…";
      try {
        const text = await invoke<string>("transcribe_voice", {
          decDir: voiceDecDir, sessionId: voiceSessionId, localId: m.local_id,
        });
        showTranscript(text);
      } catch (e) {
        transcript.className = "voice-transcript err";
        transcript.textContent = String(e);
        btnTranscribe.textContent = "重试转文字";
        btnTranscribe.disabled = false;
      }
    });

    let lastPath = "";
    const load = () =>
      invoke<any>("get_voice", {
        decDir: voiceDecDir,
        sessionId: voiceSessionId,
        localId: m.local_id,
      }).then((r) => {
        lastPath = r.exported || "";
        if (r.transcript?.trim()) showTranscript(r.transcript);
        label.textContent = `🎤 语音 ${durSec}s · ${(r.silk_size / 1024).toFixed(1)}KB`;
        // 有新转出的 WAV → 用 data URI 内嵌播放（WebView 禁 file://）
        if (r.wav_b64 && !wrap.querySelector("audio")) {
          const audio = document.createElement("audio");
          audio.className = "voice-audio";
          audio.controls = true;
          audio.preload = "metadata";
          audio.src = "data:audio/wav;base64," + r.wav_b64;
          wrap.insertBefore(audio, bar);
        }
        return r;
      });

    (wrap as any).__lazyTask = () => load().then(() => "").catch(() => "");
    lazyObserver.observe(wrap);

    btnExport.addEventListener("click", async () => {
      try {
        const r = await load();
        btnExport.textContent = r.exported ? "已导出" : "无数据";
        setTimeout(() => (btnExport.textContent = "导出原文件"), 1500);
        // 用保存对话框给出文件
        const raw = atob(r.silk_b64);
        const bytes = new Uint8Array(raw.length);
        for (let i = 0; i < raw.length; i++) bytes[i] = raw.charCodeAt(i);
        const blob = new Blob([bytes], { type: "application/octet-stream" });
        const a = document.createElement("a");
        a.href = URL.createObjectURL(blob);
        a.download = `voice_${m.local_id}.silk`;
        a.click();
        URL.revokeObjectURL(a.href);
      } catch (e) {
        setRefineStatus(String(e), true);
      }
    });
    btnOpen.addEventListener("click", async () => {
      try {
        const r = await load();
        if (r.exported) await invoke("open_file", { path: r.exported });
      } catch (e) {
        setRefineStatus(String(e), true);
      }
    });
    btnReveal.addEventListener("click", async () => {
      try {
        const r = await load();
        if (r.exported) await invoke("reveal_file", { path: r.exported });
      } catch (e) {
        setRefineStatus(String(e), true);
      }
    });

    return div;
  }

  // 图片 / 视频：只放占位 img，进入视口才请求
  if (m.kind === "图片" || m.kind === "视频") {
    const cached = mediaCache.get(m.local_id);
    if (m.kind === "视频") {
      const dur = /(\d+)秒/.exec(m.body)?.[1];
      const md5v = /md5=([0-9a-fA-F]{32})/.exec(m.body)?.[1];
      const wrap = document.createElement("div");
      wrap.className = "vid-wrap";
      bodyDiv.appendChild(wrap);

      // 封面层：先按视频真实封面定尺寸（微信里没下载也能看到封面）
      const cover = document.createElement("div");
      cover.className = "vid-cover loading";
      cover.title = "点击播放";
      wrap.appendChild(cover);
      const tag = document.createElement("div");
      tag.className = "vid-badge";
      tag.textContent = dur ? `▶ ${dur}s` : "▶";
      wrap.appendChild(tag);

      const setCover = (src: string) => {
        const probe = new Image();
        probe.onload = () => {
          const scale = Math.min(1, 360 / probe.naturalWidth, 320 / probe.naturalHeight);
          const W = Math.round(probe.naturalWidth * scale);
          const H = Math.round(probe.naturalHeight * scale);
          wrap.style.setProperty("width", W + "px", "important");
          for (const [k, v] of [["width", W + "px"], ["height", H + "px"]] as [string, string][]) {
            cover.style.setProperty(k, v, "important");
          }
          cover.style.backgroundImage = `url(${src})`;
          cover.classList.remove("loading");
        };
        probe.onerror = () => {
          cover.style.backgroundImage = `url(${src})`;
          cover.classList.remove("loading");
        };
        probe.src = src;
      };

      // 点击播放：asset 协议直读 mp4，支持拖动进度条
      let playing = false;
      const play = async () => {
        if (playing) return;
        try {
          const path = await invoke<string>("get_video_asset", {
            dbStorage: dbNow,
            decDir,
            sessionId: selected!.id,
            localId: m.local_id,
            md5: md5v ?? null,
            mediaLength: m.media_length ?? null,
          });
          const video = document.createElement("video");
          video.className = "msg-video";
          video.controls = true;
          video.autoplay = true;
          video.playsInline = true;
          video.src = convertFileSrc(path);
          cover.classList.remove("loading", "no-cover");
          cover.style.backgroundImage = "none";
          cover.textContent = "";
          cover.appendChild(video);
          cover.classList.add("playing");
          tag.style.display = "none";
          playing = true;
        } catch {
          // 只在用户点"定位"时唤起微信；浏览会话本身不弹微信
          toast("原视频未下载到本地；点右上角「缺失媒体」里的定位按钮去微信取");
        }
      };
      cover.addEventListener("click", () => void play());

      const loadCover = () =>
        runLimited(() => invoke<string>("get_video_thumb", {
          dbStorage: dbNow,
          decDir,
          sessionId: selected!.id,
          localId: m.local_id,
          md5: md5v ?? null,
        })).then((b64) => {
          const mime = b64.startsWith("iVBOR") ? "image/png" : "image/jpeg";
          const src = `data:${mime};base64,` + b64;
          setCover(src);
          return src;
        }).catch(() => {
          // 没有封面也要占位（16:9），避免容器塌陷成 0 高
          cover.classList.remove("loading");
          cover.classList.add("no-cover");
          wrap.style.setProperty("width", "360px", "important");
          cover.style.setProperty("width", "360px", "important");
          cover.style.setProperty("height", "202px", "important");
          return "";
        });
      (cover as any).__lazyTask = loadCover;
      lazyObserver.observe(cover);
      return div;
    }

    // 图片：外层 div 定尺寸 + background 渲染，避免 img 元素在 WebView2 里
    // 出现「CSS max-height 不生效 / 内联尺寸被覆盖」导致的超框与比例失真
    const img = document.createElement("div");
    img.className = "msg-img loading";
    img.title = "点击放大";
    bodyDiv.appendChild(img);
    const setPic = (src: string) => {
      const probe = new Image();
      probe.onload = () => {
        const scale = Math.min(1, 420 / probe.naturalWidth, 340 / probe.naturalHeight);
        const W = Math.round(probe.naturalWidth * scale);
        const H = Math.round(probe.naturalHeight * scale);
        img.classList.remove("loading");
        for (const [k, v] of [
          ["width", W + "px"], ["height", H + "px"],
          ["min-width", W + "px"], ["min-height", H + "px"],
          ["max-width", W + "px"], ["max-height", H + "px"],
        ] as [string, string][]) {
          img.style.setProperty(k, v, "important");
        }
        img.style.backgroundImage = `url(${src})`;
      };
      probe.onerror = () => {
        img.classList.remove("loading");
        img.style.width = "auto";
        img.style.height = "auto";
      };
      probe.src = src;
    };
    (img as any).__setPic = setPic;
    const load = () =>
      runLimited(() => invoke<string>("get_media", {
        dbStorage: dbNow,
        decDir,
        sessionId: selected!.id,
        localId: m.local_id,
        fileStem: null,
      })).then((b64) => {
        const src = `data:${mimeOf(b64)};base64,` + b64;
        mediaCache.set(m.local_id, src);
        setPic(src);
        img.addEventListener("click", () => openImageViewer(src), { once: true });
        return src;
      }).catch(async (err) => {
        // 原图拿不到：提示 + 打开微信定位
        img.remove();
        const ph = document.createElement("div");
        ph.className = "img-placeholder";
        const reason = String(err).includes("CONVERT_FAILED")
          ? "原图格式无法转换"
          : "原图未下载到本地";
        ph.innerHTML =
          `<span class="warn-text">${reason}</span><br>` +
          `<button class="src-mini-btn">打开微信定位</button>`;
        bodyDiv.appendChild(ph);
        const doLocate = async () => {
          const res = await locateInWechat(selected!.name, m.time);
          if (res.ok) {
            setRefineStatus(
              `已唤起微信并按 ${m.time} 搜出当天消息，找 ${m.sender || "发送人"} 发的图片，点开即可`,
              false
            );
          } else {
            setRefineStatus(`未能自动跳转：${res.message}（群名已可手动复制搜索）`, true);
          }
        };
        const btn = ph.querySelector("button") as HTMLButtonElement;
        btn?.addEventListener("click", () => void doLocate());
        // 这里刻意不自动唤起微信：只有用户点"打开微信定位"才动微信
        throw err;
      });
    if (cached) {
      setPic(cached);
      img.addEventListener("click", () => openImageViewer(cached), { once: true });
    } else {
      (img as any).__lazyTask = load;
      lazyObserver.observe(img);
    }
    return div;
  }

  // 位置消息：仿微信地图卡片（标题=POI 名称，副行=地址）
  if (m.kind === "位置") {
    const parts = (m.body || "").replace(/^\[位置\]\s*·?\s*/, "").split(" · ");
    const poi = parts[0] || "位置";
    const addr = parts.slice(1).join(" · ");
    const card = document.createElement("div");
    card.className = "loc-card";
    card.innerHTML = `
      <div class="loc-map"><span class="loc-pin"></span></div>
      <div class="loc-info">
        <div class="loc-name">${esc(poi)}</div>
        ${addr ? `<div class="loc-addr">${esc(addr)}</div>` : ""}
      </div>`;
    bodyDiv.appendChild(card);
    return div;
  }

  // 音视频通话：仿微信通话卡片
  if (m.kind === "音视频通话") {
    const txt = m.body || "";
    const isVideo = txt.includes("视频通话");
    const dur = /(\d+)分(\d+)秒/.exec(txt);
    const durTxt = dur ? `${dur[1]}:${String(dur[2]).padStart(2, "0")}` : "";
    const card = document.createElement("div");
    card.className = "call-card";
    card.innerHTML = `
      <span class="call-icon">${isVideo ? "📹" : "📞"}</span>
      <span class="call-txt">
        <span class="call-title">${esc(isVideo ? "视频通话" : "语音通话")}</span>
        <span class="call-sub">${durTxt ? "通话时长 " + durTxt : "通话已结束"}</span>
      </span>`;
    bodyDiv.appendChild(card);
    return div;
  }

  // 引用消息：微信式引用卡片（引用块 + 回复正文）
  if ((m.body || "").startsWith("[引用] ") && m.body.includes("\u001f")) {
    const seg = m.body.split("\u001f");
    const from = (seg[0] || "").replace(/^\[引用\]\s*@?/, "").trim();
    const quoted = (seg[1] || "").trim();
    const reply = (seg[2] || "").trim();
    const quote = document.createElement("div");
    quote.className = "quote-block";
    quote.innerHTML =
      `<div class="quote-head">${esc(from || "引用")}</div>` +
      `<div class="quote-text"></div>`;
    renderBodyWithLinks(quote.querySelector(".quote-text") as HTMLElement, quoted);
    bodyDiv.appendChild(quote);
    if (reply) {
      const r = document.createElement("div");
      r.className = "quote-reply";
      renderBodyWithLinks(r, reply);
      bodyDiv.appendChild(r);
    }
    div.classList.add("quote-msg");
    return div;
  }

  // 名片
  if ((m.body || "").startsWith("[名片] ")) {
    const mm = /^\[名片\]\s*(.*?)\s*\((.*?)\)\s*$/.exec(m.body);
    const card = document.createElement("div");
    card.className = "biz-card name-card";
    div.classList.add("card-msg");
    card.innerHTML = `
      <span class="biz-icon">👤</span>
      <span class="biz-body">
        <span class="biz-title">${esc(mm?.[1] || m.body)}</span>
        <span class="biz-sub">${esc(mm?.[2] || "个人名片")}</span>
      </span>`;
    bodyDiv.appendChild(card);
    return div;
  }

  // 红包 / 转账（body 前缀判断，兼容 kind=卡片 的 appmsg 变体）
  if (/^\[(红包\/转账|红包|转账)\]/.test(m.body || "") || m.kind === "红包" || m.kind === "转账") {
    const isTransfer = (m.body || "").includes("转账") || m.kind === "转账";
    const t = (m.body || "").replace(/^\[(红包\/转账|红包|转账)\]\s*/, "").trim();
    const card = document.createElement("div");
    card.className = "biz-card pay-card";
    div.classList.add("card-msg");
    card.innerHTML = `
      <span class="biz-icon pay">${isTransfer ? "💸" : "🧧"}</span>
      <span class="biz-body">
        <span class="biz-title">${esc(t || (isTransfer ? "转账" : "微信红包"))}</span>
        <span class="biz-sub">${isTransfer ? "转账消息" : "红包消息"}</span>
      </span>`;
    bodyDiv.appendChild(card);
    return div;
  }

  if (m.file_name) {
    div.classList.add("card-msg");
    const card = document.createElement("div");
    card.className = "biz-card";
    card.innerHTML = `<span class="biz-icon mini">📄</span><span class="biz-body"><span class="biz-title">${esc(m.file_name)}</span><span class="biz-sub">文件</span></span>`;
    const bar = document.createElement("div");
    bar.className = "file-actions";
    bodyDiv.append(card, bar);
    addFileActions(bar, { dbStorage: dbNow, fileName: m.file_name, mediaLength: m.media_length, fileTs: m.ts }, false);
    return div;
  }

  // 小程序 / 视频号 / 音乐 / 链接 / 文件 统一走卡片（后端在 body 前置了类型标签）
  {
    const txt = m.body || "";
    const tag = /^\[(小程序|视频号|视频号直播|音乐|视频链接|聊天记录|链接|文件|接龙|群接龙|群公告|群待办|微信运动|直播)\]\s*/.exec(txt);
    if (tag) {
      const kindLabel = tag[1];
      const rest = txt.slice(tag[0].length);
      const [head, ...more] = rest.split("\n");
      const iconMap: Record<string, string> = {
        小程序: "▣", 视频号: "▶", 视频号直播: "▶", 音乐: "♪", 视频链接: "▶",
        聊天记录: "☰", 链接: "🔗", 文件: "📄", 接龙: "✎", 群接龙: "✎",
        群公告: "📢", 群待办: "☑", 微信运动: "🏃", 直播: "▶",
      };
      const card = document.createElement("div");
      card.className = "biz-card";
      div.classList.add("card-msg");
      card.innerHTML = `
        <span class="biz-icon mini">${iconMap[kindLabel] || "▣"}</span>
        <span class="biz-body">
          <span class="biz-title">${esc(head || kindLabel)}</span>
          <span class="biz-sub">${esc(kindLabel)}</span>
        </span>`;
      bodyDiv.appendChild(card);
      if (more.length) {
        const detail = document.createElement("div");
        detail.className = "biz-detail";
        renderBodyWithLinks(detail, more.join("\n").trim());
        bodyDiv.appendChild(detail);
      }
      return div;
    }
  }

  // 文本类
  renderBodyWithLinks(bodyDiv, m.body);

  return div;
}

/** 首次渲染 / 筛选切换：重置分页 */
function renderMessages() {
  const box = $("msg-list");
  const filter = $<HTMLSelectElement>("msg-type-filter").value;
  const dbNow = dbPath.trim();
  renderShown = currentMsgs.filter((m) => {
    if (filter && m.kind !== filter) return false;
    return inDateRange(m);
  });
  const unparsed = currentMsgs.filter((m) => m.parsed === false).length;
  const countEl = $("msg-count");
  const rangeHint = hasDateRange() ? ` · ${rangeLabel()}` : "";
  if (unparsed > 0) {
    countEl.innerHTML = `${renderShown.length}/${currentMsgs.length} 条${esc(rangeHint)} · <span class="warn-text">${unparsed} 条未识别</span>`;
    countEl.title = `${unparsed} 条消息类型无法解析，可在筛选中选「未识别」查看并反馈`;
  } else {
    countEl.textContent = `${renderShown.length}/${currentMsgs.length} 条${rangeHint}`;
    countEl.title = hasDateRange() ? `已按日期范围 ${rangeLabel()} 筛选` : "全部消息类型均已成功解析";
  }
  box.innerHTML = "";
  box.scrollTop = 0;
  renderOffset = 0;
  if (!renderShown.length) {
    box.innerHTML = `<div class="empty">${filter ? "该类型没有消息" : hasDateRange() ? "该日期范围内没有消息" : "没有消息"}</div>`;
    return;
  }
  appendPage();
}

/** 追加一页（80 条），用 fragment 批量插入 */
function appendPage() {
  const box = $("msg-list");
  const dbNow = dbPath.trim();
  const end = Math.min(renderOffset + PAGE_SIZE, renderShown.length);
  const frag = document.createDocumentFragment();
  for (let i = renderOffset; i < end; i++) {
    frag.appendChild(buildMsgDiv(renderShown[i], dbNow));
  }
  // 移除旧的"加载更多"提示
  box.querySelector(".load-more")?.remove();
  box.appendChild(frag);
  renderOffset = end;
  if (renderOffset < renderShown.length) {
    const more = document.createElement("div");
    more.className = "load-more";
    more.textContent = `已加载 ${renderOffset}/${renderShown.length}，继续下滑加载…`;
    box.appendChild(more);
  }
}

// 滚动：自动加载下一页 + 维护"回最新"按钮
$("msg-list").addEventListener("scroll", () => {
  const box = $("msg-list");
  // 距底部距离
  const dist = box.scrollHeight - box.scrollTop - box.clientHeight;
  updateToLatestButton(dist > 240);
  if (renderOffset >= renderShown.length) return;
  if (dist < 400) {
    appendPage();
  }
});

/** 显隐"回最新"按钮 */
function updateToLatestButton(show: boolean) {
  const btn = $("btn-to-latest");
  btn.classList.toggle("hidden", !show);
}

/** 跳到最新消息（滚到底 + 补齐剩余分页） */
function scrollToLatest(smooth = true) {
  const box = $("msg-list");
  // 先把剩余分页全部补齐（最多补 20 页防止极端情况卡住）
  let guard = 0;
  while (renderOffset < renderShown.length && guard++ < 20) {
    appendPage();
  }
  requestAnimationFrame(() => {
    box.scrollTo({ top: box.scrollHeight, behavior: smooth ? "smooth" : "auto" });
    updateToLatestButton(false);
  });
}

$("btn-to-latest").addEventListener("click", (e) => {
  e.stopPropagation();
  scrollToLatest(true);
});


// 类型筛选
$("msg-type-filter").addEventListener("change", () => {
  if (selected) renderMessages();
});



// ---------- 正文链接渲染 ----------
function renderBodyWithLinks(container: HTMLElement, text: string) {
  const re = /(https?:\/\/[^\s)）>"'<>]+)/g;
  let last = 0;
  let m: RegExpExecArray | null;
  while ((m = re.exec(text)) !== null) {
    if (m.index > last) appendTextWithEmoji(container, text.slice(last, m.index));
    const url = m[1];
    const a = document.createElement("a");
    a.className = "msg-link";
    a.href = url;
    a.textContent = url;
    a.title = url;
    a.addEventListener("click", async (ev) => {
      ev.preventDefault();
      try {
        await invoke("open_url", { url });
      } catch {
        window.open(url);
      }
    });
    container.appendChild(a);
    last = m.index + m[0].length;
  }
  if (last < text.length) appendTextWithEmoji(container, text.slice(last));
}

// ---------- 源文件查看器 ----------
async function openSourceViewer(m: Msg) {
  document.getElementById("src-viewer")?.remove();

  const mask = document.createElement("div");
  mask.id = "src-viewer";
  mask.className = "src-viewer";

  const panel = document.createElement("div");
  panel.className = "src-panel";

  const head = document.createElement("div");
  head.className = "src-head";
  const title = document.createElement("div");
  title.className = "src-title";
  title.textContent = `原始记录 · local_id=${m.local_id} · ${m.time}`;
  const tools = document.createElement("div");
  tools.className = "src-tools";
  const btnCopy = document.createElement("button");
  btnCopy.textContent = "复制全部";
  const btnSave = document.createElement("button");
  btnSave.textContent = "保存为文件";
  const btnClose = document.createElement("button");
  btnClose.textContent = "✕";
  tools.append(btnCopy, btnSave, btnClose);
  head.append(title, tools);
  panel.appendChild(head);

  const body = document.createElement("div");
  body.className = "src-body";
  body.textContent = "加载中…";
  panel.appendChild(body);

  btnCopy.addEventListener("click", async (e) => {
    e.stopPropagation();
    try {
      await navigator.clipboard.writeText(body.dataset.raw || body.textContent || "");
      btnCopy.textContent = "已复制";
      setTimeout(() => (btnCopy.textContent = "复制全部"), 1200);
    } catch {
      btnCopy.textContent = "复制失败";
    }
  });
  btnSave.addEventListener("click", (e) => {
    e.stopPropagation();
    const raw = body.dataset.raw;
    if (!raw) return;
    const blob = new Blob([raw], { type: "text/plain;charset=utf-8" });
    const a = document.createElement("a");
    a.href = URL.createObjectURL(blob);
    a.download = `msg_${m.local_id}_${m.time.replace(/[: ]/g, "-")}.txt`;
    a.click();
    URL.revokeObjectURL(a.href);
  });
  btnClose.addEventListener("click", (e) => {
    e.stopPropagation();
    close();
  });
  mask.addEventListener("click", (ev) => {
    if (ev.target === mask) close();
  });
  const keyHandler = (ev: KeyboardEvent) => {
    if (ev.key === "Escape") close();
  };
  document.addEventListener("keydown", keyHandler);
  function close() {
    mask.remove();
    document.removeEventListener("keydown", keyHandler);
  }

  document.body.appendChild(mask);
  mask.appendChild(panel);

  try {
    const raw = await invoke<any>("get_msg_source", {
      decDir,
      groupId: selected!.id,
      localId: m.local_id,
    });
    const text = [
      `================ 消息原始记录 ================`,
      `表名           : ${raw.table}`,
      `local_id       : ${raw.local_id}`,
      `server_id      : ${raw.server_id}`,
      `local_type     : ${raw.local_type}  (0x${raw.local_type.toString(16)})`,
      `sort_seq       : ${raw.sort_seq}`,
      `real_sender_id : ${raw.real_sender_id}`,
      `发送者         : ${raw.sender}`,
      `create_time    : ${raw.create_time}  (${raw.create_time_text})`,
      `status         : ${raw.status}`,
      `server_seq     : ${raw.server_seq}`,
      ``,
      `---------- compress_content ----------`,
      raw.compress_content || "(空)",
      ``,
      `---------- message_content（已解压原文）----------`,
      raw.raw_text || "(空)",
      ``,
      `---------- message_content（原始字节 hex，前 4KB）----------`,
      raw.raw_hex || "(空)",
      ``,
      `---------- packed_info_data ----------`,
      raw.packed_info || "(空)",
      ``,
      `---------- 关联本地媒体文件 ----------`,
      raw.media_files || "(无)",
      ``,
      `---------- 解析后的展示内容 ----------`,
      `类型: ${m.kind}`,
      `正文: ${m.body}`,
      m.file_name ? `文件名: ${m.file_name}` : "",
      m.url ? `链接: ${m.url}` : "",
    ].join("\n");
    body.textContent = text;
    body.dataset.raw = text;
  } catch (e) {
    body.textContent = "读取失败：" + String(e);
  }
}

// ---------- 图片全屏查看器 ----------
function openImageViewer(src: string) {
  document.getElementById("img-viewer")?.remove();

  const mask = document.createElement("div");
  mask.id = "img-viewer";
  mask.className = "img-viewer";

  const img = document.createElement("img");
  img.src = src;
  mask.appendChild(img);

  const tools = document.createElement("div");
  tools.className = "viewer-tools";
  const btnIn = document.createElement("button");
  btnIn.textContent = "＋ 放大";
  const btnOut = document.createElement("button");
  btnOut.textContent = "－ 缩小";
  const btnFit = document.createElement("button");
  btnFit.textContent = "适应窗口";
  const btnOne = document.createElement("button");
  btnOne.textContent = "1:1";
  const btnClose = document.createElement("button");
  btnClose.textContent = "✕ 关闭";
  tools.append(btnIn, btnOut, btnOne, btnFit, btnClose);
  mask.appendChild(tools);

  const hint = document.createElement("div");
  hint.className = "viewer-hint";
  hint.textContent = "滚轮缩放 · 按住拖动 · 双击适应窗口 · ESC 关闭";
  mask.appendChild(hint);

  // 状态
  let scale = 1, tx = 0, ty = 0, baseFit = 1;
  const apply = () => {
    img.style.transform = `translate(${tx}px, ${ty}px) scale(${scale})`;
  };
  const fit = () => {
    if (!img.naturalWidth || !img.naturalHeight) return;
    // 小图（小于窗口）按原始像素显示；大图缩到窗口内
    const vw = window.innerWidth * 0.96;
    const vh = window.innerHeight * 0.94;
    const fitScale = Math.min(vw / img.naturalWidth, vh / img.naturalHeight);
    baseFit = fitScale < 1 ? fitScale : 1;
    scale = baseFit;
    tx = 0; ty = 0;
    apply();
  };
  img.addEventListener("load", fit);
  setTimeout(fit, 60);

  // 滚轮缩放（以鼠标为中心）
  mask.addEventListener("wheel", (ev) => {
    ev.preventDefault();
    const factor = ev.deltaY < 0 ? 1.15 : 1 / 1.15;
    scale = Math.min(Math.max(scale * factor, 0.05), 12);
    apply();
  }, { passive: false });

  // 拖动
  let dragging = false, sx = 0, sy = 0, ox = 0, oy = 0;
  mask.addEventListener("mousedown", (ev) => {
    if ((ev.target as HTMLElement).tagName === "BUTTON") return;
    dragging = true;
    mask.classList.add("grabbing");
    sx = ev.clientX; sy = ev.clientY; ox = tx; oy = ty;
    ev.preventDefault();
  });
  window.addEventListener("mousemove", (ev) => {
    if (!dragging) return;
    tx = ox + (ev.clientX - sx);
    ty = oy + (ev.clientY - sy);
    apply();
  });
  window.addEventListener("mouseup", () => {
    dragging = false;
    mask.classList.remove("grabbing");
  });

  // 双击适应
  mask.addEventListener("dblclick", (ev) => {
    if ((ev.target as HTMLElement).tagName === "BUTTON") return;
    fit();
  });

  btnIn.addEventListener("click", (ev) => { ev.stopPropagation(); scale = Math.min(scale * 1.25, 12); apply(); });
  btnOut.addEventListener("click", (ev) => { ev.stopPropagation(); scale = Math.max(scale / 1.25, 0.05); apply(); });
  btnOne.addEventListener("click", (ev) => { ev.stopPropagation(); scale = 1; tx = 0; ty = 0; apply(); });
  btnFit.addEventListener("click", (ev) => { ev.stopPropagation(); fit(); });
  btnClose.addEventListener("click", (ev) => { ev.stopPropagation(); close(); });

  function close() {
    mask.remove();
    document.removeEventListener("keydown", keyHandler);
  }
  const keyHandler = (e: KeyboardEvent) => {
    if (e.key === "Escape") close();
    if (e.key === "+" || e.key === "=") { scale = Math.min(scale * 1.25, 12); apply(); }
    if (e.key === "-") { scale = Math.max(scale / 1.25, 0.05); apply(); }
    if (e.key === "0") fit();
  };
  document.addEventListener("keydown", keyHandler);

  document.body.appendChild(mask);
  fit();
}

/** 复制文本到剪贴板（Tauri WebView 优先 clipboard API，失败降级 execCommand） */
async function copyText(t: string): Promise<boolean> {
  try {
    await navigator.clipboard.writeText(t);
    return true;
  } catch {
    try {
      const ta = document.createElement("textarea");
      ta.value = t;
      ta.style.position = "fixed";
      ta.style.opacity = "0";
      document.body.appendChild(ta);
      ta.select();
      try {
        return document.execCommand("copy");
      } finally {
        ta.remove();
      }
    } catch {
      return false;
    }
  }
}

/**
 * "12-12 11:21" / "2026-12-12 11:21:33" → "2026-12-12"（微信日期搜索格式）
 * 缺年份时补当前年份（历史消息只可能更早，跨年最多错一年）。
 */
function toSearchDate(t?: string | null): string | null {
  if (!t) return null;
  const full = t.match(/^(\d{4})-(\d{2})-(\d{2})/);
  if (full) return `${full[1]}-${full[2]}-${full[3]}`;
  const md = t.match(/^(\d{1,2})-(\d{1,2})/);
  if (md) {
    const y = new Date().getFullYear();
    return `${y}-${md[1].padStart(2, "0")}-${md[2].padStart(2, "0")}`;
  }
  return null;
}

/**
 * 唤起微信并搜索会话（可选再按日期搜索当天消息）。
 * 后端（wechat_ui.rs）会：恢复窗口 → ALT 唤醒前台许可 → 抢前台 →
 * 点击搜索框 → 剪贴板粘贴群名 → 回车进会话 →（传了 time 时）清空搜索框 →
 * 键入 YYYY-MM-DD → 回车，列出当天消息。
 * 返回真实结果，前端不得再把失败显示成"已定位"。
 */
async function locateInWechat(
  sessionName: string,
  time?: string | null
): Promise<{ ok: boolean; message: string }> {
  try {
    const r = await invoke<any>("open_wechat_chat", {
      sessionName,
      searchDate: toSearchDate(time),
    });
    return { ok: !!r?.ok, message: String(r?.message ?? "") };
  } catch (e) {
    return { ok: false, message: String(e) };
  }
}

let toastTimer = 0;
function toast(msg: string) {
  let el = document.getElementById("toast");
  if (!el) {
    el = document.createElement("div");
    el.id = "toast";
    el.className = "toast";
    document.body.appendChild(el);
  }
  el.textContent = msg;
  el.classList.add("show");
  window.clearTimeout(toastTimer);
  toastTimer = window.setTimeout(() => el.classList.remove("show"), 1600);
}

// ---------- 提炼 ----------
// ---------- AI 右侧面板 ----------
function setAiState(state: "idle" | "running" | "done" | "error") {
  const el = $("ai-side-state");
  el.textContent =
    state === "running" ? "进行中" : state === "done" ? "完成" : state === "error" ? "失败" : "空闲";
  el.className = "badge" + (state === "done" ? " ok" : state === "error" ? " err" : state === "running" ? " warn" : "");
  $("ai-side").classList.toggle("running", state === "running");
}
function setAiStatus(text: string) { $("ai-status").textContent = text; }
/** 会话类型中文名，与侧栏、提炼进度共用同一套说法 */
function sessionKindLabel(kind: string): string {
  return kind === "group" ? "群聊" : kind === "official" ? "公众号" : kind === "service" ? "服务号" : "私聊";
}
function setAiProgress(pct: number) {
  $("ai-progress-bar").style.width = Math.max(0, Math.min(100, pct)) + "%";
}
/** 结果区渲染：纯文本 + URL 可直接点击打开 */
function renderResultWithLinks(pre: HTMLElement, text: string) {
  pre.textContent = "";
  const re = /https?:\/\/[^\s<>"'）)】\]]+/g;
  let last = 0;
  let m: RegExpExecArray | null;
  while ((m = re.exec(text)) !== null) {
    if (m.index > last) pre.appendChild(document.createTextNode(text.slice(last, m.index)));
    const url = m[0];
    const a = document.createElement("a");
    a.href = url;
    a.textContent = url;
    a.title = url;
    a.addEventListener("click", async (ev) => {
      ev.preventDefault();
      try {
        await invoke("open_url", { url });
      } catch {
        window.open(url);
      }
    });
    pre.appendChild(a);
    last = m.index + url.length;
  }
  if (last < text.length) pre.appendChild(document.createTextNode(text.slice(last)));
}
/** 结果区：只有真实内容才允许复制 */
function setAiResult(text: string, copyable = true) {
  renderResultWithLinks($("result"), text);
  const disabled = !copyable || !text.trim();
  $<HTMLButtonElement>("btn-ai-copy").disabled = disabled;
  $<HTMLButtonElement>("mcp-share").disabled = disabled;
}
function resetAiPanel() {
  setAiState("idle");
  setAiStatus("选择会话并点「AI 提炼」，进度会显示在这里。");
  setAiProgress(0);
  setAiResult("还没有结果", false);
  clearAiLog();
}

// ---------- 实时解析步骤日志 ----------
const AI_PHASE_META: Record<string, { tag: string; from: number; to: number }> = {
  dump: { tag: "读取", from: 0, to: 4 },
  filter: { tag: "筛选", from: 4, to: 4 },
  scan: { tag: "消息", from: 4, to: 12 },
  images: { tag: "图片", from: 12, to: 42 },
  files: { tag: "文件", from: 42, to: 62 },
  links: { tag: "链接", from: 62, to: 70 },
  ai: { tag: "AI", from: 70, to: 99 },
  done: { tag: "完成", from: 100, to: 100 },
};
const aiLogKeys = new Map<string, HTMLLIElement>();
let aiLogCount = 0;
function clearAiLog() {
  $("ai-log").innerHTML = "";
  aiLogKeys.clear();
  aiLogCount = 0;
  $("ai-log-count").textContent = "";
  $("ai-log-wrap").classList.add("hidden");
}
type LogStatus = "pending" | "ok" | "fail";
function pushAiLog(key: string, text: string, status: LogStatus) {
  const wrap = $("ai-log-wrap");
  wrap.classList.remove("hidden");
  let li = aiLogKeys.get(key);
  if (!li) {
    li = document.createElement("li");
    li.className = "ai-log-item";
    const dot = document.createElement("span");
    dot.className = "dot";
    const tagEl = document.createElement("span");
    tagEl.className = "step-tag";
    const txtEl = document.createElement("span");
    txtEl.className = "txt";
    li.append(dot, tagEl, txtEl);
    $("ai-log").appendChild(li);
    aiLogKeys.set(key, li);
    aiLogCount++;
    $("ai-log-count").textContent = `${aiLogCount} 步`;
  }
  const phase = key.split(":")[0];
  const meta = AI_PHASE_META[phase];
  li.className = `ai-log-item ${status}`;
  (li.querySelector(".step-tag") as HTMLElement).textContent = meta?.tag || "步骤";
  (li.querySelector(".txt") as HTMLElement).textContent = text;
  const box = $("ai-log");
  box.scrollTop = box.scrollHeight;
}
function aiProgress(pct: number) {
  setAiProgress(Math.max(0, Math.min(100, pct)));
}

let refineBusy = false;
let pendingRefine: { fromTs: number | null; toTs: number | null; extra: string; pid: string } | null = null;

/** 提炼前：扫描非文字内容并弹出勾选面板 */
async function openContextPicker(): Promise<void> {
  const btn = $<HTMLButtonElement>("btn-refine");
  if (!selected) { setRefineStatus("先选一个会话", true); return; }
  if (!cfg?.providers.length) { setRefineStatus("先到设置页配置 AI 供应商", true); return; }
  const pid = cfg.active_provider || cfg.providers[0].id;
  linkCookies = {};
  pendingRefine = {
    fromTs: rangeFrom ? rangeFromTs() : null,
    toTs: rangeTo ? rangeToTs() : null,
    extra: $<HTMLInputElement>("extra-prompt").value,
    pid,
  };
  const old = btn.textContent;
  btn.disabled = true;
  btn.textContent = "扫描中…";
  const source = { dbStorage: dbPath.trim(), decDir, sessionId: selected.id };
  try {
    const items = await invoke<ContextItem[]>("refine_scan_context", {
      decDir: source.decDir,
      groupId: source.sessionId,
      fromTs: pendingRefine.fromTs,
      toTs: pendingRefine.toTs,
    });
    if (selected?.id === source.sessionId && decDir === source.decDir) renderContextPicker(items, source);
  } catch (e) {
    setRefineStatus(String(e), true);
  } finally {
    btn.disabled = false;
    btn.textContent = old;
  }
}

/** 链接 Cookie（url -> Cookie 头），用于需登录的抓取 */
let linkCookies: Record<string, string> = {};
let editingCookieUrl = "";

function renderContextPicker(items: ContextItem[], source: { dbStorage: string; decDir: string; sessionId: string }) {
  const list = document.getElementById("ctx-list")!;
  list.innerHTML = "";
  const hint = document.getElementById("ctx-hint")!;
  hint.textContent = items.length ? `共 ${items.length} 项` : "没有附件";
  const groups = new Map<string, ContextItem[]>();
  for (const it of items) {
    const arr = groups.get(it.kind) || [];
    arr.push(it);
    groups.set(it.kind, arr);
  }
  for (const [kind, arr] of groups) {
    const title = document.createElement("div");
    title.className = "ctx-group";
    title.textContent = `${kind}（${arr.length}）`;
    list.appendChild(title);
    for (const it of arr) {
      const row = document.createElement("label");
      row.className = "ctx-item";
      row.innerHTML = `<input type="checkbox" value="${esc(it.key)}" checked /><span class="ctx-label">${esc(it.label)}</span><span class="ctx-detail">${esc(it.detail)}</span>`;
      const labelEl = row.querySelector(".ctx-label") as HTMLElement;
      // 图片：拉缩略图，点开看大图
      if (it.kind === "图片" && it.localId != null && selected) {
        const img = document.createElement("img");
        img.className = "ctx-thumb";
        img.alt = "";
        row.insertBefore(img, labelEl);
        void (async () => {
          try {
            const b64 = await invoke<string>("get_media_thumb", {
              dbStorage: dbPath.trim(),
              decDir,
              sessionId: selected!.id,
              localId: it.localId,
            });
            const src = `data:${mimeOf(b64)};base64,` + b64;
            img.src = src;
            img.addEventListener("click", async (ev) => {
              ev.preventDefault();
              ev.stopPropagation();
              // 能拿原图就看原图，拿不到就把缩略图放大
              let full = src;
              try {
                const b2 = await invoke<string>("get_media", {
                  dbStorage: dbPath.trim(),
                  decDir,
                  sessionId: selected!.id,
                  localId: it.localId,
                  fileStem: null,
                });
                full = `data:${mimeOf(b2)};base64,` + b2;
              } catch {
                /* 原图缺失，用缩略图 */
              }
              openImageViewer(full);
            });
          } catch {
            img.remove();
          }
        })();
      }
      addAttachmentPreview(row, it, source);
      // 链接：需要登录时可填 Cookie
      if (it.kind === "链接") {
        const btn = document.createElement("button");
        btn.type = "button";
        btn.className = "ctx-login" + (linkCookies[it.label] ? " on" : "");
        btn.textContent = linkCookies[it.label] ? "已登录" : "登录";
        btn.addEventListener("click", (ev) => {
          ev.preventDefault();
          ev.stopPropagation();
          openCookieModal(it.label);
        });
        row.appendChild(btn);
      }
      list.appendChild(row);
    }
  }
  $("ctx-picker").classList.remove("hidden");
}

function closeContextPicker() {
  closeAttachmentPreview();
  $("ctx-picker").classList.add("hidden");
}

async function runRefine(included: string[]) {
  const btn = $<HTMLButtonElement>("btn-refine");
  const keep = pendingRefine;
  if (!selected || !keep) return;
  setRefineStatus(hasDateRange() ? `AI 提炼中（${rangeLabel()}）…` : "AI 提炼中（全部时间）…");
  setAiState("running");
  setAiStatus(`正在读取${sessionKindLabel(selected.kind)}消息…`);
  setAiProgress(0);
  clearAiLog();
  setAiResult("正在等待 AI 输出…", false);
  refineBusy = true;
  btn.textContent = "停止";
  btn.classList.add("danger");
  try {
    const text = await invoke<string>("refine_group", {
      decDir,
      dbStorage: dbPath.trim(),
      groupId: selected.id,
      groupName: selected.name,
      providerId: keep.pid,
      extraPrompt: keep.extra,
      fromTs: keep.fromTs,
      toTs: keep.toTs,
      included,
      linkCookies,
    });
    setAiResult(text);
    aiProgress(100);
    setAiState("done");
    setAiStatus("分析完成");
    setRefineStatus("完成");
  } catch (e) {
    setAiState("error");
    setAiStatus("失败：" + e);
    setRefineStatus("失败：" + e, true);
    pushAiLog("error", "提炼失败：" + e, "fail");
  } finally {
    refineBusy = false;
    btn.textContent = "AI 提炼";
    btn.classList.remove("danger");
    stopAiTicker();
  }
}

// 勾选面板按钮
$("ctx-select-all").addEventListener("click", () => {
  document.querySelectorAll<HTMLInputElement>("#ctx-list input[type=checkbox]").forEach((x) => (x.checked = true));
});
$("ctx-none").addEventListener("click", () => {
  document.querySelectorAll<HTMLInputElement>("#ctx-list input[type=checkbox]").forEach((x) => (x.checked = false));
});
$("ctx-close").addEventListener("click", closeContextPicker);
$("ctx-cancel").addEventListener("click", closeContextPicker);
$("ctx-start").addEventListener("click", () => {
  const keys = Array.from(
    document.querySelectorAll<HTMLInputElement>("#ctx-list input[type=checkbox]:checked")
  ).map((x) => x.value);
  closeContextPicker();
  void runRefine(keys);
});

// ---------- 链接 Cookie 弹窗 ----------
function openCookieModal(url: string) {
  editingCookieUrl = url;
  $("cookie-url").textContent = url;
  $<HTMLTextAreaElement>("cookie-input").value = linkCookies[url] || "";
  $("cookie-modal").classList.remove("hidden");
  setTimeout(() => $<HTMLTextAreaElement>("cookie-input").focus(), 60);
}
function closeCookieModal() {
  $("cookie-modal").classList.add("hidden");
}
$("cookie-close").addEventListener("click", closeCookieModal);
$("cookie-cancel").addEventListener("click", closeCookieModal);
$("cookie-modal").addEventListener("click", (e) => {
  if (e.target === document.getElementById("cookie-modal")) closeCookieModal();
});
$("cookie-save").addEventListener("click", () => {
  const val = $<HTMLTextAreaElement>("cookie-input").value.trim();
  if (editingCookieUrl) {
    if (val) linkCookies[editingCookieUrl] = val;
    else delete linkCookies[editingCookieUrl];
  }
  closeCookieModal();
  // 刷新按钮状态
  document.querySelectorAll<HTMLButtonElement>("#ctx-list .ctx-login").forEach((b) => {
    // 按钮前面的 label 文本就是 url
    const row = b.closest(".ctx-item");
    const url = row?.querySelector(".ctx-label")?.textContent || "";
    const on = !!linkCookies[url];
    b.classList.toggle("on", on);
    b.textContent = on ? "已登录" : "登录";
  });
});

$("btn-refine").addEventListener("click", async () => {
  const btn = $<HTMLButtonElement>("btn-refine");
  if (refineBusy) {
    try {
      await invoke("cancel_refine");
      btn.textContent = "停止中…";
      setAiStatus("正在停止…");
    } catch (e) {
      setRefineStatus(String(e), true);
    }
    return;
  }
  if (!cfg?.providers.length) { setRefineStatus("先到设置页配置 AI 供应商", true); return; }
  await openContextPicker();
});

// ---------- AI 分析进度（实时步骤） ----------
(async () => {
  await listen<any>("refine-progress", (ev) => {
    const p = ev.payload;
    if (!selected) return;
    const phase: string = p.phase || "";
    const meta = AI_PHASE_META[phase];
    const done = typeof p.done === "number" ? p.done : 0;
    const total = typeof p.total === "number" ? p.total : 0;
    // 进度条：按阶段权重推进
    if (meta && meta.to > meta.from) {
      const local = total > 0 ? Math.min(1, done / total) : 0;
      aiProgress(meta.from + (meta.to - meta.from) * local);
    }
    if (phase === "done") aiProgress(100);
    // 日志行
    if (p.text) {
      const key = String(p.key || `${phase}:${done}`);
      const status: LogStatus = p.status === "fail" ? "fail" : p.status === "pending" ? "pending" : "ok";
      pushAiLog(key, String(p.text), status);
    }
    // 顶部状态文案
    if (p.text && phase !== "ai") setAiStatus(String(p.text));
    if (phase === "ai") {
      setAiStatus(String(p.text || "正在调用 AI 综合分析…"));
      if (p.status === "pending") startAiTicker(String(p.text || undefined));
      else stopAiTicker();
    }
  });
})();

// ---------- AI 动画（右侧面板内） ----------
const AI_STATUS_STEPS = [
  "AI 正在研读消息…",
  "正在识别图片 / 视频 / 文件等非文本内容…",
  "正在提取关键信息与 Prompt 原文…",
  "正在生成结构化报告…",
];
let aiTimer: number | null = null;
function startAiTicker(text?: string) {
  stopAiTicker();
  setAiStatus(text || AI_STATUS_STEPS[0]);
  let i = 0;
  aiTimer = window.setInterval(() => {
    i = (i + 1) % AI_STATUS_STEPS.length;
    setAiStatus(AI_STATUS_STEPS[i]);
  }, 3800);
}
function stopAiTicker() {
  if (aiTimer) { clearInterval(aiTimer); aiTimer = null; }
}

function setRefineStatus(t: string, err = false) {
  const el = $("refine-status");
  el.textContent = t;
  el.className = "hint" + (err ? " err" : "");
}
$("btn-ai-copy").addEventListener("click", async () => {
  const t = $("result").textContent || "";
  if (!t.trim()) return;
  const btn = $<HTMLButtonElement>("btn-ai-copy");
  try {
    await navigator.clipboard.writeText(t);
    btn.textContent = "已复制";
    setTimeout(() => (btn.textContent = "复制"), 1200);
  } catch {
    const ta = document.createElement("textarea");
    ta.value = t;
    document.body.appendChild(ta);
    ta.select();
    document.execCommand("copy");
    ta.remove();
    btn.textContent = "已复制";
    setTimeout(() => (btn.textContent = "复制"), 1200);
  }
});

// ---------- 后台图片密钥监听 ----------
(async () => {
  await listen<any>("media-key-watch", () => {
    setLoadHint("图片密钥监听中：在微信里看任意一张聊天图片即可自动获取");
  });
  await listen<any>("media-key-found", () => {
    setLoadHint("图片密钥已自动获取，正在刷新图片…");
    if (selected) selectSession(selected);
  });
})();

// ---------- 重启微信抓取 ----------

// ---------- 设置 ----------
initMcp(copyText, toast);

// ---------- 品牌 ----------
function initBrand() {
  $<HTMLImageElement>("brand-logo-sm").src = logoSm;
  $<HTMLImageElement>("brand-logo").src = logoLg;
}
initBrand();

async function loadCfg() {
  cfg = await invoke<AppConfig>("get_config");
  $<HTMLTextAreaElement>("refine-prompt").value = cfg.refine_prompt;
  renderProviders();
  $<HTMLInputElement>("transcription-model").value = cfg.transcription_model || "whisper-1";
  $<HTMLSelectElement>("transcription-provider").value = cfg.transcription_provider || "";
  void refreshTranscriptionProbe();
  if (cfg.db_storage) dbPath = cfg.db_storage;
  if (cfg.decrypted_dir) decDir = cfg.decrypted_dir;
}
/** 供应商列表：使用中高亮 + 行内「使用 / 测试 / 编辑 / 删除」 */
function fillTranscriptionProviders() {
  const select = document.getElementById("transcription-provider") as HTMLSelectElement | null;
  if (!select || !cfg) return;
  const keep = select.value || cfg.transcription_provider || "";
  select.innerHTML = `<option value="">跟随当前供应商</option>` +
    cfg.providers.map((p) => `<option value="${esc(p.id)}">${esc(p.name)}</option>`).join("");
  select.value = cfg.providers.some((p) => p.id === keep) ? keep : "";
}

function renderProviders() {
  const box = document.getElementById("prov-rows");
  if (!box || !cfg) return;
  box.innerHTML = "";
  if (!cfg.providers.length) {
    box.innerHTML = `<div class="hint">还没有供应商，点右上角「新增供应商」。</div>`;
    fillTranscriptionProviders();
    return;
  }
  const activeId = cfg.active_provider || cfg.providers[0].id;
  for (const p of cfg.providers) {
    const isActive = p.id === activeId;
    const row = document.createElement("div");
    row.className = "prov-row" + (isActive ? " active" : "");
    row.innerHTML = `
      <div class="prov-main">
        <div class="prov-name">${esc(p.name)}${isActive ? '<span class="prov-badge">使用中</span>' : ""}</div>
        <div class="prov-sub">${esc(p.model || "未设置模型")} · ${esc(p.base_url || "未填 Base URL")}</div>
      </div>
      <div class="prov-actions">
        <button class="prov-use" ${isActive ? "disabled" : ""}>${isActive ? "当前使用" : "使用"}</button>
        <button class="prov-test">测试</button>
        <button class="prov-edit">编辑</button>
        <button class="prov-del">删除</button>
      </div>
      <div class="prov-result hint hidden"></div>`;
    row.querySelector<HTMLButtonElement>(".prov-use")!.addEventListener("click", async () => {
      cfg!.active_provider = p.id;
      await invoke("save_config", { cfg });
      renderProviders();
      toast(`已切换到「${p.name}」`);
    });
    row.querySelector<HTMLButtonElement>(".prov-test")!.addEventListener("click", async (ev) => {
      const btn = ev.currentTarget as HTMLButtonElement;
      const out = row.querySelector(".prov-result") as HTMLElement;
      btn.disabled = true;
      out.classList.remove("hidden");
      out.className = "prov-result hint";
      out.textContent = "测试中…";
      try {
        const r = await invoke<string>("test_provider", { provider: p });
        out.textContent = "✓ 连接成功：" + r.slice(0, 40);
        out.className = "prov-result hint ok";
      } catch (e) {
        out.textContent = "✗ 失败：" + String(e);
        out.className = "prov-result hint err";
      } finally {
        btn.disabled = false;
      }
    });
    row.querySelector<HTMLButtonElement>(".prov-edit")!.addEventListener("click", () => openProviderModal(p.id));
    row.querySelector<HTMLButtonElement>(".prov-del")!.addEventListener("click", async () => {
      if (!confirm(`删除供应商「${p.name}」？`)) return;
      cfg!.providers = cfg!.providers.filter((x) => x.id !== p.id);
      if (!cfg!.providers.some((x) => x.id === cfg!.active_provider)) {
        cfg!.active_provider = cfg!.providers[0]?.id || "";
      }
      await invoke("save_config", { cfg });
      renderProviders();
    });
    box.appendChild(row);
  }
  fillTranscriptionProviders();
}
function findProvider(id: string) { return cfg!.providers.find((p) => p.id === id); }

/** 模型下拉里"手动输入"的哨兵值 */
const CUSTOM_MODEL = "__custom_model__";

function currentModelValue(): string {
  const sel = $<HTMLSelectElement>("p-model-select");
  if (sel.value === CUSTOM_MODEL) {
    return $<HTMLInputElement>("p-model-custom").value.trim();
  }
  return (sel.value || "").trim();
}

/** 用模型列表重建下拉；保留当前值（不在列表里也置顶保留），并带一个「手动输入…」入口 */
function fillModelSelect(models: string[], current: string) {
  const sel = $<HTMLSelectElement>("p-model-select");
  const customInput = $<HTMLInputElement>("p-model-custom");
  sel.innerHTML = "";
  const list = [...models];
  if (current && !list.includes(current) && current !== CUSTOM_MODEL) {
    list.unshift(current);
  }
  for (const m of list) {
    const o = document.createElement("option");
    o.value = m;
    o.textContent = m;
    sel.appendChild(o);
  }
  const custom = document.createElement("option");
  custom.value = CUSTOM_MODEL;
  custom.textContent = "手动输入…";
  if (!list.length && !current) {
    const ph = document.createElement("option");
    ph.value = "";
    ph.textContent = "（点右侧「获取模型」或选手动输入）";
    ph.disabled = true;
    sel.appendChild(ph);
  }
  sel.appendChild(custom);

  if (current && current !== CUSTOM_MODEL && list.includes(current)) {
    sel.value = current;
  } else if (list.length) {
    sel.value = list[0];
  } else {
    sel.value = "";
  }
  if (sel.value === CUSTOM_MODEL) {
    customInput.classList.remove("hidden");
  } else {
    customInput.classList.add("hidden");
  }
}

let editingProviderId: string | null = null;

function openProviderModal(id?: string) {
  editingProviderId = id ?? null;
  const p = id ? findProvider(id) : null;
  $("prov-modal-title").textContent = p ? "编辑供应商" : "新增供应商";
  $("prov-status").textContent = "";
  $("prov-status").className = "hint";
  $<HTMLInputElement>("p-name").value = p?.name ?? "";
  $<HTMLSelectElement>("p-protocol").value = p?.protocol ?? "openai";
  $<HTMLInputElement>("p-base").value = p?.base_url ?? "";
  $<HTMLInputElement>("p-key").value = p?.api_key ?? "";
  $<HTMLInputElement>("p-key").type = "password";
  $<HTMLButtonElement>("btn-key-eye").textContent = "👁";
  $<HTMLInputElement>("p-temp").value = String(p?.temperature ?? 0.3);
  $<HTMLInputElement>("p-max").value = String(p?.max_tokens ?? 4096);
  $<HTMLTextAreaElement>("p-headers").value = (p?.extra_headers ?? []).map((h) => h.join(": ")).join("\n");
  fillModelSelect([], p?.model ?? "");
  modelsFetchedFor = "";
  $("prov-modal").classList.remove("hidden");
}
function closeProviderModal() {
  $("prov-modal").classList.add("hidden");
}

function collectProvider(): Provider {
  const headers = $<HTMLTextAreaElement>("p-headers").value.split("\n").map((l) => l.trim()).filter(Boolean).map((l) => {
    const i = l.indexOf(":");
    return i > 0 ? [l.slice(0, i).trim(), l.slice(i + 1).trim()] : [l, ""];
  });
  return {
    id: editingProviderId || newId(),
    name: $<HTMLInputElement>("p-name").value.trim() || "未命名供应商",
    protocol: $<HTMLSelectElement>("p-protocol").value,
    base_url: $<HTMLInputElement>("p-base").value.trim(),
    api_key: $<HTMLInputElement>("p-key").value,
    model: currentModelValue() || "gpt-4o-mini",
    temperature: parseFloat($<HTMLInputElement>("p-temp").value) || 0.3,
    max_tokens: parseInt($<HTMLInputElement>("p-max").value) || 4096,
    extra_headers: headers,
  };
}

$("btn-prov-new").addEventListener("click", () => openProviderModal());
$("prov-modal-x").addEventListener("click", closeProviderModal);
$("prov-modal-cancel").addEventListener("click", closeProviderModal);
$("prov-modal").addEventListener("click", (e) => {
  if (e.target === document.getElementById("prov-modal")) closeProviderModal();
});
// 一键填入 DeepSeek 官方配置（弹窗内）
$("btn-prov-preset-deepseek").addEventListener("click", () => {
  $<HTMLInputElement>("p-name").value = "DeepSeek 官方";
  $<HTMLSelectElement>("p-protocol").value = "openai";
  $<HTMLInputElement>("p-base").value = "https://api.deepseek.com/v1";
  $<HTMLInputElement>("p-key").value = "";
  fillModelSelect(["deepseek-chat", "deepseek-reasoner"], "deepseek-chat");
  $<HTMLInputElement>("p-temp").value = "0.3";
  $<HTMLInputElement>("p-max").value = "8192";
  $<HTMLTextAreaElement>("p-headers").value = "";
  $("prov-status").textContent = "已填入 DeepSeek 官方配置，请填 API Key 后保存";
  $("prov-status").className = "hint";
});

$("prov-modal-save").addEventListener("click", async () => {
  const p = collectProvider();
  if (editingProviderId) {
    const idx = cfg!.providers.findIndex((x) => x.id === editingProviderId);
    if (idx >= 0) cfg!.providers[idx] = p;
    else cfg!.providers.push(p);
  } else {
    cfg!.providers.push(p);
  }
  if (!cfg!.active_provider) cfg!.active_provider = p.id;
  await invoke("save_config", { cfg });
  closeProviderModal();
  renderProviders();
  toast("供应商已保存");
});
/** 上次拉取模型时的 provider 签名（base_url|api_key），避免重复请求 */
let modelsFetchedFor = "";
async function fetchModels(): Promise<string[]> {
  const p = collectProvider();
  const status = $("prov-status");
  status.textContent = "拉取模型中…";
  status.className = "hint";
  try {
    const list = await invoke<string[]>("list_models", { provider: p });
    const current = currentModelValue();
    fillModelSelect(list, current);
    status.textContent =
      list.length > 0
        ? `已获取 ${list.length} 个模型，点模型下拉选择`
        : "接口未返回模型，可在「手动输入…」里填";
    status.className = "hint ok";
    modelsFetchedFor = `${p.base_url}|${p.api_key}`;
    return list;
  } catch (e) {
    status.textContent = "拉取失败：" + e;
    status.className = "hint err";
    return [];
  }
}
$("btn-prov-models").addEventListener("click", () => void fetchModels());
// 点模型下拉时：还没拉取过且已有 Base URL/Key，则先静默拉取一次
$<HTMLSelectElement>("p-model-select").addEventListener("focus", () => {
  const p = collectProvider();
  if (!modelsFetchedFor && p.base_url && p.api_key) void fetchModels();
});
// 选「手动输入…」时显示文本框
$<HTMLSelectElement>("p-model-select").addEventListener("change", () => {
  const sel = $<HTMLSelectElement>("p-model-select");
  const customInput = $<HTMLInputElement>("p-model-custom");
  if (sel.value === CUSTOM_MODEL) {
    customInput.classList.remove("hidden");
    customInput.focus();
  } else {
    customInput.classList.add("hidden");
  }
});
// API Key 明文/密文切换
$("btn-key-eye").addEventListener("click", () => {
  const k = $<HTMLInputElement>("p-key");
  const show = k.type === "password";
  k.type = show ? "text" : "password";
  const b = $<HTMLButtonElement>("btn-key-eye");
  b.textContent = show ? "🙈" : "👁";
  b.title = show ? "隐藏明文" : "显示明文";
});
// 联系作者：复制 QQ / 点击直接打开 QQ 会话
$("btn-copy-qq").addEventListener("click", async () => {
  const ok = await copyText("1011890989");
  toast(ok ? "QQ 号已复制：1011890989" : "复制失败，请手动记下 QQ：1011890989");
});
$("link-qq").addEventListener("click", async (ev) => {
  ev.preventDefault();
  const url = "https://wpa.qq.com/msgrd?v=3&uin=1011890989&site=qq&menu=yes";
  try {
    await invoke("open_url", { url });
  } catch {
    window.open(url);
  }
});
$("btn-save-prompt").addEventListener("click", async () => {
  cfg!.refine_prompt = $<HTMLTextAreaElement>("refine-prompt").value;
  await invoke("save_config", { cfg });
  setRefineStatus("提示词已保存");
});
$("filter").addEventListener("input", renderSessions);

// ---------- 自定义日期选择器 ----------
class DatePicker {
  root: HTMLElement;
  input: HTMLInputElement;
  value = "";
  private panel: HTMLElement | null = null;
  private backdrop: HTMLElement | null = null;
  private viewYear = new Date().getFullYear();
  private viewMonth = new Date().getMonth();

  constructor(rootId: string) {
    this.root = $(rootId);
    this.input = this.root.querySelector(".dp-input") as HTMLInputElement;
    this.input.addEventListener("click", (e) => {
      e.stopPropagation();
      this.toggle();
    });
    const clearEl = this.root.querySelector(".dp-clear") as HTMLElement;
    clearEl.addEventListener("click", (e) => {
      e.stopPropagation();
      this.set("");
    });
    document.addEventListener("click", () => this.close());
  }

  set(v: string) {
    this.value = v;
    this.input.value = v;
    this.close();
  }

  private close() {
    if (this.backdrop) {
      this.backdrop.remove();
      this.backdrop = null;
    }
    this.panel = null;
  }

  private toggle() {
    if (this.panel) { this.close(); return; }
    if (this.value) {
      const [y, m] = this.value.split("-").map(Number);
      this.viewYear = y; this.viewMonth = m - 1;
    }
    this.render();
    document.addEventListener("click", () => {}, { once: true });
  }

  private render() {
    this.panel?.remove();
    const panel = document.createElement("div");
    panel.className = "dp-panel";
    panel.addEventListener("click", (e) => e.stopPropagation());

    const head = document.createElement("div");
    head.className = "dp-head";
    const monthLabel = document.createElement("div");
    monthLabel.className = "dp-month";
    monthLabel.textContent = `${this.viewYear} 年 ${this.viewMonth + 1} 月`;
    const nav = document.createElement("div");
    nav.className = "dp-nav";
    const prevY = document.createElement("button");
    prevY.textContent = "«";
    const prevM = document.createElement("button");
    prevM.textContent = "‹";
    const nextM = document.createElement("button");
    nextM.textContent = "›";
    const nextY = document.createElement("button");
    nextY.textContent = "»";
    const shift = (dy: number, dm: number) => {
      const d = new Date(this.viewYear, this.viewMonth + dm, 1);
      this.viewYear = d.getFullYear();
      this.viewMonth = d.getMonth();
      this.render();
    };
    prevY.addEventListener("click", () => shift(-1, 0));
    prevM.addEventListener("click", () => shift(0, -1));
    nextM.addEventListener("click", () => shift(0, 1));
    nextY.addEventListener("click", () => shift(1, 0));
    nav.append(prevY, prevM, nextM, nextY);
    head.append(monthLabel, nav);
    panel.appendChild(head);

    const grid = document.createElement("div");
    grid.className = "dp-grid";
    for (const w of ["日", "一", "二", "三", "四", "五", "六"]) {
      const el = document.createElement("div");
      el.className = "dp-wd";
      el.textContent = w;
      grid.appendChild(el);
    }
    const first = new Date(this.viewYear, this.viewMonth, 1);
    const startDow = first.getDay();
    const daysInMonth = new Date(this.viewYear, this.viewMonth + 1, 0).getDate();
    const prevDays = new Date(this.viewYear, this.viewMonth, 0).getDate();
    const todayStr = this.fmt(new Date());
    const cells: { label: number; date: Date; mute: boolean }[] = [];
    for (let i = startDow - 1; i >= 0; i--) {
      const d = new Date(this.viewYear, this.viewMonth - 1, prevDays - i);
      cells.push({ label: d.getDate(), date: d, mute: true });
    }
    for (let d = 1; d <= daysInMonth; d++) {
      cells.push({ label: d, date: new Date(this.viewYear, this.viewMonth, d), mute: false });
    }
    while (cells.length % 7 !== 0) {
      const lastDate = cells[cells.length - 1].date;
      const d = new Date(lastDate.getFullYear(), lastDate.getMonth(), lastDate.getDate() + 1);
      cells.push({ label: d.getDate(), date: d, mute: true });
    }
    for (const c of cells) {
      const el = document.createElement("div");
      const ds = this.fmt(c.date);
      el.className = "dp-cell" + (c.mute ? " mute" : "") + (ds === todayStr ? " today" : "") + (ds === this.value ? " sel" : "");
      el.textContent = String(c.label);
      el.addEventListener("click", () => {
        if (c.mute) {
          this.viewYear = c.date.getFullYear();
          this.viewMonth = c.date.getMonth();
        }
        this.set(ds);
      });
      grid.appendChild(el);
    }
    panel.appendChild(grid);

    const foot = document.createElement("div");
    foot.className = "dp-head";
    const btnToday = document.createElement("button");
    btnToday.textContent = "今天";
    btnToday.style.fontSize = "12px";
    btnToday.addEventListener("click", () => {
      const t = new Date();
      this.viewYear = t.getFullYear();
      this.viewMonth = t.getMonth();
      this.set(this.fmt(t));
    });
    const btnClear = document.createElement("button");
    btnClear.textContent = "清除";
    btnClear.style.fontSize = "12px";
    btnClear.addEventListener("click", () => this.set(""));
    foot.append(btnToday, btnClear);
    panel.appendChild(foot);

    // 居中 modal：无论控件在哪个角落都能完整显示
    const backdrop = document.createElement("div");
    backdrop.className = "dp-backdrop";
    backdrop.appendChild(panel);
    backdrop.addEventListener("click", (e) => {
      if (e.target === backdrop) this.close();
    });
    document.body.appendChild(backdrop);
    this.backdrop = backdrop;
    this.panel = panel;
  }

  private fmt(d: Date) {
    const y = d.getFullYear();
    const m = String(d.getMonth() + 1).padStart(2, "0");
    const dd = String(d.getDate()).padStart(2, "0");
    return `${y}-${m}-${dd}`;
  }
}

const dateFrom = new DatePicker("dp-from");
const dateTo = new DatePicker("dp-to");

// ---------- 日期范围（工具栏控件，默认「全部时间」） ----------
const DATE_RANGE_KEY = "wechat-refinery-date-range";
let rangeFrom = "";
let rangeTo = "";
try {
  const raw = localStorage.getItem(DATE_RANGE_KEY);
  if (raw) {
    const v = JSON.parse(raw) as { from?: string; to?: string };
    rangeFrom = v.from || "";
    rangeTo = v.to || "";
  }
} catch {
  /* WebView2 某些策略下 localStorage 不可用，忽略 */
}
function rangeFromTs(): number {
  return rangeFrom ? Math.floor(new Date(rangeFrom + "T00:00:00").getTime() / 1000) : 0;
}
function rangeToTs(): number {
  return rangeTo ? Math.floor(new Date(rangeTo + "T23:59:59").getTime() / 1000) : 0;
}
function hasDateRange(): boolean {
  return !!(rangeFrom || rangeTo);
}
function inDateRange(m: Msg): boolean {
  const f = rangeFromTs();
  const t = rangeToTs();
  if (f && m.ts < f) return false;
  if (t && m.ts > t) return false;
  return true;
}
function fmtRangeDay(d: string): string {
  const parts = d.split("-");
  return parts.length === 3 ? `${parts[1]}-${parts[2]}` : d;
}
function rangeLabel(): string {
  if (!rangeFrom && !rangeTo) return "全部时间";
  if (rangeFrom && rangeTo) {
    return rangeFrom === rangeTo ? fmtRangeDay(rangeFrom) : `${fmtRangeDay(rangeFrom)} ~ ${fmtRangeDay(rangeTo)}`;
  }
  return rangeFrom ? `${fmtRangeDay(rangeFrom)} 起` : `截至 ${fmtRangeDay(rangeTo)}`;
}
function saveDateRange() {
  try { localStorage.setItem(DATE_RANGE_KEY, JSON.stringify({ from: rangeFrom, to: rangeTo })); } catch { /* 忽略 */ }
}
function applyDateRangeUI() {
  const btn = $("date-range-trigger");
  const text = $("date-range-text");
  const clear = $("date-range-clear");
  btn.classList.toggle("active", hasDateRange());
  clear.classList.toggle("hidden", !hasDateRange());
  text.textContent = rangeLabel();
  btn.title = hasDateRange() ? `日期范围 ${rangeLabel()} · 点击修改` : "全部时间 · 点击选择日期范围";
  saveDateRange();
}
function fmtYmd(d: Date): string {
  const y = d.getFullYear();
  const m = String(d.getMonth() + 1).padStart(2, "0");
  const dd = String(d.getDate()).padStart(2, "0");
  return `${y}-${m}-${dd}`;
}
function syncRangeInputs() {
  dateFrom.set(rangeFrom);
  dateTo.set(rangeTo);
  markQuickActive();
}
function markQuickActive(quick?: string) {
  document.querySelectorAll<HTMLButtonElement>(".date-modal-quick button").forEach((b) => {
    b.classList.toggle("on", !!quick && b.dataset.quick === quick);
  });
}
function openDateModal() {
  $("date-modal").classList.remove("hidden");
  syncRangeInputs();
}
function closeDateModal() {
  $("date-modal").classList.add("hidden");
}
function commitDateRange() {
  const f = dateFrom.value;
  const t = dateTo.value;
  rangeFrom = f;
  rangeTo = t && f && t < f ? f : t;
  applyDateRangeUI();
  closeDateModal();
  if (selected) renderMessages();
  setRefineStatus(hasDateRange() ? `已按日期范围筛选：${rangeLabel()}` : "已恢复显示全部时间");
}
$("date-range-trigger").addEventListener("click", () => openDateModal());
$("date-range-clear").addEventListener("click", (e) => {
  e.stopPropagation();
  rangeFrom = "";
  rangeTo = "";
  applyDateRangeUI();
  if (selected) renderMessages();
  setRefineStatus("已恢复显示全部时间");
});
$("date-modal-close").addEventListener("click", () => closeDateModal());
$("date-modal-apply").addEventListener("click", () => commitDateRange());
$("date-modal-clear").addEventListener("click", () => {
  dateFrom.set("");
  dateTo.set("");
  markQuickActive("all");
});
$("date-modal").addEventListener("click", (e) => {
  if (e.target === $("date-modal")) closeDateModal();
});
document.querySelectorAll<HTMLButtonElement>(".date-modal-quick button").forEach((btn) => {
  btn.addEventListener("click", () => {
    const q = btn.dataset.quick || "";
    if (q === "all") {
      dateFrom.set("");
      dateTo.set("");
    } else if (q === "today") {
      const d = fmtYmd(new Date());
      dateFrom.set(d);
      dateTo.set(d);
    } else {
      const days = Number(q) || 7;
      const to = new Date();
      const from = new Date();
      from.setDate(from.getDate() - (days - 1));
      dateFrom.set(fmtYmd(from));
      dateTo.set(fmtYmd(to));
    }
    markQuickActive(q);
  });
});
document.addEventListener("keydown", (e) => {
  if (e.key === "Escape" && !$("date-modal").classList.contains("hidden")) closeDateModal();
});
applyDateRangeUI();

// ---------- 实时监听（后端 watcher + 前端兜底轮询）----------
let autoRefreshTimer: number | null = null;
let lastMaxTs = 0;
let applying = false;
let watchUnlisten: Array<() => void> = [];
/** 未读数：会话 id -> 本地累计（只读客户端拿不到微信已读状态） */
let unreadMap: Record<string, number> = {};
/** 已知的会话最后消息时间，用于识别哪个会话来了新消息 */
let knownLastTime: Record<string, number> = {};

const APP_TITLE = "微信AI提炼";

function unreadTotal(): number {
  let n = 0;
  for (const v of Object.values(unreadMap)) n += v;
  return n;
}

/** 未读总数写进窗口标题，最小化时任务栏也能看到 */
function syncTitle() {
  try {
    const n = unreadTotal();
    void getCurrentWindow().setTitle(n > 0 ? `(${n}) ${APP_TITLE}` : APP_TITLE);
  } catch {
    /* 标题更新失败不影响主流程 */
  }
}

/** 增量同步结果落地：刷新会话列表、追加当前会话消息、累计未读 */
async function applySyncResult(
  res: { changed?: boolean; decrypted?: number; max_ts?: number },
  opts: { newMessage?: boolean; silent?: boolean } = {},
): Promise<void> {
  if (applying) return;
  const maxTs = Number(res.max_ts || 0);
  if (!res.changed && maxTs <= lastMaxTs) return;
  applying = true;
  try {
    lastMaxTs = Math.max(lastMaxTs, maxTs);
    const prevTimes = knownLastTime;
    const newSessions = await invoke<Session[]>("list_sessions", { decDir });
    sessions = newSessions;
    const nowTimes: Record<string, number> = {};
    for (const s of sessions) nowTimes[s.id] = s.last_time;

    // 新消息：对比上次已知时间；当前选中的会话不算未读
    if (opts.newMessage) {
      const hit: Session[] = [];
      for (const s of sessions) {
        const before = prevTimes[s.id];
        if (before !== undefined && s.last_time > before && s.id !== selected?.id) {
          unreadMap[s.id] = (unreadMap[s.id] || 0) + 1;
          hit.push(s);
        }
      }
      if (hit.length && !opts.silent) {
        const names = hit.slice(0, 3).map((s) => s.name);
        toast(`新消息 · ${names.join("、")}${hit.length > 3 ? ` 等 ${hit.length} 个会话` : ""}`);
      }
    }
    knownLastTime = nowTimes;
    if (selected) {
      const fresh = sessions.find((s) => s.id === selected!.id);
      if (fresh) selected = fresh;
    }
    renderSessions();
    syncTitle();

    // 当前会话：只追加新消息，保留滚动位置语义
    if (selected) {
      const box = $("msg-list");
      const atBottom = box.scrollHeight - box.scrollTop - box.clientHeight < 120;
      const before = currentMsgs.length;
      const refreshed = await invoke<Msg[]>("dump_group", { decDir, groupId: selected.id });
      const added = refreshed.length - before;
      currentMsgs = refreshed;
      if (added > 0) {
        const dbNow2 = dbPath.trim();
        const frag = document.createDocumentFragment();
        for (let i = before; i < refreshed.length; i++) {
          const el = buildMsgDiv(refreshed[i], dbNow2);
          el.classList.add("new-flash");
          frag.appendChild(el);
        }
        // 若当前有筛选，需要重建
        const filter = $<HTMLSelectElement>("msg-type-filter").value;
        if (filter || hasDateRange()) {
          renderMessages();
        } else {
          box.querySelector(".load-more")?.remove();
          box.appendChild(frag);
          renderOffset = refreshed.length;
          $("msg-count").textContent = `${refreshed.length}/${refreshed.length} 条`;
          box.scrollTo({ top: box.scrollHeight, behavior: atBottom ? "smooth" : "auto" });
        }
      }
    }
    setLoadHint(`已自动同步 ${res.decrypted || 0} 个库 · 新内容已更新`, false);
  } catch {
    /* 静默失败，下一轮 / 下一次事件再试 */
  } finally {
    applying = false;
  }
}

/** 前端兜底轮询（窗口被节流或事件丢失时用） */
async function autoRefreshOnce(): Promise<void> {
  const dbNow = dbPath.trim();
  if (!dbNow || !decDir || applying) return;
  try {
    const res = await invoke<any>("sync_latest", { dbStorage: dbNow });
    await applySyncResult(res, { newMessage: !!res.changed, silent: true });
  } catch {
    /* 静默失败，下次再试 */
  }
}

/** 订阅后端 watcher：wechat-sync 心跳、wechat-new 新消息 */
let watchGen = 0;
async function startBackendWatch(db: string): Promise<void> {
  stopBackendWatch();
  const mine = ++watchGen;
  try {
    await invoke("start_watch", { dbStorage: db });
    if (mine !== watchGen) return; // 期间已切换账号/停止
    const u1 = await listen<any>("wechat-sync", (ev) => {
      void applySyncResult(ev.payload || {}, { silent: true });
    });
    const u2 = await listen<any>("wechat-new", (ev) => {
      void applySyncResult(ev.payload || {}, { newMessage: true });
      void refreshReminders();
    });
    if (mine !== watchGen) {
      // 订阅回来前已被取代：撤掉新订阅，避免双份刷新
      u1();
      u2();
      return;
    }
    watchUnlisten.push(u1, u2);
  } catch {
    /* 启动失败时前端轮询仍可兜底 */
  }
}

function stopBackendWatch(): void {
  watchGen++;
  for (const u of watchUnlisten) {
    try {
      u();
    } catch {
      /* ignore */
    }
  }
  watchUnlisten = [];
  void invoke("stop_watch").catch(() => {});
}

function startAutoRefresh(intervalMs = 15000) {
  stopAutoRefresh();
  const badge = document.getElementById("sync-badge");
  if (badge) {
    badge.textContent = "实时监听";
    badge.className = "badge ok";
    badge.title = `后台每 3 秒检查微信新消息；界面每 ${Math.round(intervalMs / 1000)} 秒兜底同步`;
  }
  autoRefreshTimer = window.setInterval(() => void autoRefreshOnce(), intervalMs);
}
function stopAutoRefresh() {
  if (autoRefreshTimer) {
    clearInterval(autoRefreshTimer);
    autoRefreshTimer = null;
  }
  const badge = document.getElementById("sync-badge");
  if (badge) {
    badge.textContent = "监听已暂停";
    badge.className = "badge warn";
  }
}

// 窗口获得焦点时立即同步一次（用户在微信里看完回来就能看到）
window.addEventListener("focus", () => {
  if (decDir) void autoRefreshOnce();
});
// 切换页面可见性也要同步
document.addEventListener("visibilitychange", () => {
  if (!document.hidden && decDir) void autoRefreshOnce();
});

// ---------- 左右面板收起 / 展开 ----------
const LAYOUT_KEY = "wechat-refinery-layout";
interface LayoutState { sidebar: boolean; ai: boolean; }
function loadLayout(): LayoutState {
  try {
    const raw = localStorage.getItem(LAYOUT_KEY);
    if (raw) {
      const v = JSON.parse(raw) as Partial<LayoutState>;
      return { sidebar: !!v.sidebar, ai: !!v.ai };
    }
  } catch {
    /* WebView2 某些策略下 localStorage 不可用，忽略 */
  }
  return { sidebar: false, ai: false };
}
function saveLayout(s: LayoutState) {
  try { localStorage.setItem(LAYOUT_KEY, JSON.stringify(s)); } catch { /* 忽略 */ }
}
const layoutState = loadLayout();
// 收起动画进行中先不让展开条占位，等侧栏收完再淡入
const railTimers: Record<string, number> = {};
function syncRail(key: string, btn: HTMLElement, collapsed: boolean, instant = false) {
  if (railTimers[key]) {
    clearTimeout(railTimers[key]);
    delete railTimers[key];
  }
  btn.classList.remove("rail-leaving");
  if (!collapsed) {
    if (btn.classList.contains("hidden")) return;
    if (instant) {
      btn.classList.add("hidden");
      return;
    }
    // 展开时先播放退场动画，再隐藏
    btn.classList.add("rail-leaving");
    railTimers[key] = window.setTimeout(() => {
      btn.classList.remove("rail-leaving");
      btn.classList.add("hidden");
      delete railTimers[key];
    }, 170);
    return;
  }
  if (instant) {
    btn.classList.remove("hidden");
    return;
  }
  railTimers[key] = window.setTimeout(() => {
    btn.classList.remove("hidden");
    delete railTimers[key];
  }, 230);
}
let layoutReady = false;
function applyLayout() {
  $("sidebar").classList.toggle("collapsed", layoutState.sidebar);
  $("ai-side").classList.toggle("collapsed", layoutState.ai);
  syncRail("sidebar", $("btn-sidebar-expand"), layoutState.sidebar, !layoutReady);
  syncRail("ai", $("btn-ai-expand"), layoutState.ai, !layoutReady);
  const sbToggle = $("btn-sidebar-collapse");
  sbToggle.title = layoutState.sidebar ? "展开会话列表（Ctrl+Shift+B）" : "收起会话列表（Ctrl+Shift+B）";
  sbToggle.setAttribute("aria-expanded", String(!layoutState.sidebar));
  const aiToggle = $("btn-ai-collapse");
  aiToggle.title = layoutState.ai ? "展开 AI 面板（Ctrl+Shift+A）" : "收起 AI 面板（Ctrl+Shift+A）";
  aiToggle.setAttribute("aria-expanded", String(!layoutState.ai));
  layoutReady = true;
  saveLayout(layoutState);
}
function setSidebarCollapsed(collapsed: boolean) {
  layoutState.sidebar = collapsed;
  applyLayout();
}
function setAiCollapsed(collapsed: boolean) {
  layoutState.ai = collapsed;
  applyLayout();
}
$("btn-sidebar-collapse").addEventListener("click", () => setSidebarCollapsed(true));
$("btn-sidebar-expand").addEventListener("click", () => setSidebarCollapsed(false));
$("btn-ai-collapse").addEventListener("click", () => setAiCollapsed(true));
$("btn-ai-expand").addEventListener("click", () => setAiCollapsed(false));
document.addEventListener("keydown", (e) => {
  if (!e.ctrlKey || !e.shiftKey) return;
  if (e.code === "KeyB") { e.preventDefault(); setSidebarCollapsed(!layoutState.sidebar); }
  else if (e.code === "KeyA") { e.preventDefault(); setAiCollapsed(!layoutState.ai); }
});
applyLayout();

// ---------- 主题切换 ----------
const THEME_KEY = "wechat-refinery-theme";
function applyTheme(theme: "dark" | "light") {
  // 先改 DOM（保证一定生效）
  if (theme === "light") {
    document.documentElement.setAttribute("data-theme", "light");
  } else {
    document.documentElement.removeAttribute("data-theme");
  }
  const btn = document.getElementById("btn-theme") as HTMLButtonElement | null;
  if (btn) {
    btn.textContent = theme === "light" ? "深色" : "浅色";
    btn.title = theme === "light" ? "切换到深色" : "切换到浅色";
  }
  // 持久化，失败不影响切换
  try {
    localStorage.setItem(THEME_KEY, theme);
  } catch {
    /* WebView2 某些策略下 localStorage 不可用，忽略 */
  }
}
function toggleTheme() {
  const cur = document.documentElement.getAttribute("data-theme") === "light" ? "light" : "dark";
  applyTheme(cur === "light" ? "dark" : "light");
}
// ---------- 微信版本锁定 ----------
interface VersionGuard {
  current?: string | null;
  installed: string[];
  baseline?: string | null;
  upgraded: boolean;
  cleaned: string[];
  updaterDisabled: boolean;
}

async function renderGuard(g: VersionGuard) {
  const el = document.getElementById("guard-status");
  if (!el) return;
  const parts = [
    `当前：${g.current ?? "未知"}`,
    `基线：${g.baseline ?? "未锁定"}`,
    `更新器：${g.updaterDisabled ? "未发现" : "仍在（未改动）"}`,
  ];
  if (g.installed.length > 1) parts.push(`版本目录：${g.installed.join(" / ")}`);
  el.textContent = parts.join(" · ");
  el.className = "hint" + (g.upgraded ? " err" : g.updaterDisabled ? " ok" : "");
  if (g.upgraded) {
    // 升级后仍在支持范围（4.0~4.2.x）就不弹窗打扰，只更新状态文本；不支持才弹
    let supported = true;
    try {
      const vc = await invoke<VersionCheck>("check_wechat_version");
      supported = vc.supported;
    } catch { /* 判断不了按支持处理，不打扰 */ }
    if (!supported) {
      void dialogMessage(
        `检测到微信已升级到 ${g.installed[g.installed.length - 1]}（基线 ${g.baseline}）。

` +
          "新版本不在支持范围（4.0~4.2.x），依赖它的功能会失效。建议重装基线版本，再点「记录版本基线」。",
        { title: "微信版本已变化", kind: "warning" }
      );
    } else {
      el.textContent += " · 已升级（仍在支持范围）";
    }
  }
}

// ---------- 微信版本（合并版：当前状态 + 可切换版本 + 下载入口） ----------
interface VersionOverview {
  current?: string | null;
  baselineSupported: string;
  isBaseline: boolean;
  inSupportedRange: boolean;
  installed: string[];
  running?: string | null;
  installDir?: string | null;
  updaterPresent: boolean;
}

async function renderVersionOverview(): Promise<void> {
  const badge = document.getElementById("ver-current-badge");
  const sum = document.getElementById("ver-summary");
  const hintEl = document.getElementById("ver-hint");
  const listEl = document.getElementById("ver-installed");
  if (!badge || !sum || !hintEl || !listEl) return;
  let v: VersionOverview;
  try {
    v = await invoke<VersionOverview>("version_overview");
  } catch (e) {
    badge.textContent = "检查失败";
    badge.className = "badge err";
    sum.textContent = String(e);
    hintEl.textContent = "";
    listEl.classList.add("hidden");
    return;
  }
  const cur = v.current || "未知";
  // 徽章
  if (v.isBaseline) {
    badge.textContent = `微信 ${cur} · 已验证`;
    badge.className = "badge ok";
  } else if (v.inSupportedRange) {
    badge.textContent = `微信 ${cur} · 未验证`;
    badge.className = "badge warn";
  } else {
    badge.textContent = `微信 ${cur} · 不支持`;
    badge.className = "badge err";
  }
  // 摘要
  const curCls = v.isBaseline ? "vs-ok" : v.inSupportedRange ? "vs-warn" : "vs-err";
  const curTxt = v.isBaseline ? "已验证支持" : v.inSupportedRange ? "未验证（可能识别不到路径/抓不到密钥）" : "不在支持范围（仅 4.0~4.2.x）";
  sum.innerHTML =
    `<div><span class="vs-k">当前版本</span> <span class="vs-v">${esc(cur)}</span> <span class="${curCls}">${curTxt}</span></div>` +
    `<div><span class="vs-k">实测基线</span> <span class="vs-v">${esc(v.baselineSupported)}</span></div>` +
    `<div><span class="vs-k">更新器</span> ${v.updaterPresent ? '<span class="vs-warn">仍在（可能被微信自动升级）</span>' : '<span class="vs-ok">未发现</span>'}</div>` +
    (v.installDir ? `<div><span class="vs-k">安装目录</span> ${esc(v.installDir)}</div>` : "");

  // 提示
  if (v.isBaseline) {
    hintEl.textContent = "";
    hintEl.className = "hint";
  } else if (v.inSupportedRange) {
    hintEl.textContent =
      "同大版本的其他小版本路径结构与库格式可能不同；识别不到路径或抓不到密钥多半是这个原因。建议换到实测基线版本。";
    hintEl.className = "hint";
  } else {
    hintEl.textContent = "当前版本不在支持范围，核心功能会失效。请安装实测基线版本。";
    hintEl.className = "hint err";
  }

  // 已安装版本列表（可切换）
  if (v.installed.length > 1) {
    listEl.classList.remove("hidden");
    listEl.innerHTML =
      `<div class="hint">本机已安装的版本（可直接用对应目录里的 Weixin.exe 启动）</div>` +
      v.installed
        .map((ver) => {
          const isBase = ver === v.baselineSupported;
          const isRunning = ver === v.running;
          const tags =
            (isBase ? `<span class="vv-tag base">实测基线</span>` : "") +
            (isRunning ? `<span class="vv-tag run">正在运行</span>` : "");
          return `<div class="ver-ver-row"><span class="vv-name">${esc(ver)}</span>${tags}<span class="vv-a"></span></div>`;
        })
        .join("");
  } else {
    listEl.classList.add("hidden");
    listEl.innerHTML = "";
  }
}

document.getElementById("btn-ver-refresh")?.addEventListener("click", () => void renderVersionOverview());
document.getElementById("btn-ver-open-dir")?.addEventListener("click", async () => {
  try {
    const dir = await invoke<string>("open_weixin_dir");
    toast("已打开：" + dir);
  } catch (e) {
    toast("打开失败：" + e);
  }
});
document.getElementById("btn-ver-download")?.addEventListener("click", async () => {
  const url = "https://pc.weixin.qq.com/";
  try {
    await invoke("open_url", { url });
  } catch {
    window.open(url);
  }
});

async function refreshGuard() {
  try {
    const g = await invoke<VersionGuard>("check_version_guard");
    void renderGuard(g);
    return g;
  } catch (e) {
    const el = document.getElementById("guard-status");
    if (el) {
      el.textContent = "版本检查失败：" + e;
      el.className = "hint err";
    }
    return null;
  }
}

$("btn-save-transcription-model").addEventListener("click", async () => {
  if (!cfg) return;
  const model = $<HTMLInputElement>("transcription-model").value.trim();
  if (!model) { toast("请填写语音转写模型名称"); return; }
  const previous = { model: cfg.transcription_model, provider: cfg.transcription_provider };
  cfg.transcription_model = model;
  cfg.transcription_provider = $<HTMLSelectElement>("transcription-provider").value;
  try {
    await invoke("save_config", { cfg });
    probeCache = null;
    void refreshTranscriptionProbe(true);
    toast("语音转写设置已保存");
  }
  catch (e) {
    cfg.transcription_model = previous.model;
    cfg.transcription_provider = previous.provider;
    toast(String(e));
  }
});

// ---------- 语音转写能力探测 ----------
interface TranscriptionProbe { supported: boolean; provider: string; models: string[]; message: string; }
let probeCache: { at: number; value: TranscriptionProbe } | null = null;

async function refreshTranscriptionProbe(force = false) {
  const el = document.getElementById("transcription-status");
  if (!el) return;
  if (!force && probeCache && Date.now() - probeCache.at < 60_000) {
    renderTranscriptionProbe(probeCache.value);
    return;
  }
  el.className = "hint";
  el.textContent = "正在检测该供应商是否支持音频转写…";
  try {
    const value = await invoke<TranscriptionProbe>("probe_transcription");
    probeCache = { at: Date.now(), value };
    renderTranscriptionProbe(value);
  } catch (e) {
    el.className = "hint err";
    el.textContent = "检测失败：" + e;
  }
}

function renderTranscriptionProbe(p: TranscriptionProbe) {
  const el = document.getElementById("transcription-status");
  if (!el) return;
  el.className = "hint " + (p.supported ? "ok" : "err");
  el.textContent = (p.supported ? "✓ 可转写 · " : "✗ 不可转写 · ") + (p.provider ? `「${p.provider}」` : "") + p.message;
}

// ---------- 微信存储路径 ----------
interface WechatStoragePathInfo { configuredPath: string; effectivePath: string; isManual: boolean }
let storagePathBusy = false;

async function refreshWechatStoragePath() {
  try {
    const info = await invoke<WechatStoragePathInfo>("get_wechat_storage_path");
    $<HTMLInputElement>("wechat-storage-path").value = info.effectivePath;
    $("wechat-path-mode").textContent = info.isManual ? "手动设置" : "系统自动识别";
    $("wechat-path-status").textContent = info.effectivePath
      ? `当前路径：${info.effectivePath}` : "未识别到微信存储目录，可选择文件夹后保存。";
    $("wechat-path-status").className = "hint";
    if (cfg) cfg.wechat_storage_path = info.configuredPath;
  } catch (e) {
    $("wechat-path-status").textContent = String(e);
    $("wechat-path-status").className = "hint err";
  }
}

$("btn-wechat-path-browse").addEventListener("click", async () => {
  try {
    const path = await dialogOpen({ directory: true, multiple: false, title: "选择微信存储文件夹" });
    if (typeof path === "string") $<HTMLInputElement>("wechat-storage-path").value = path;
  } catch (e) { toast(String(e)); }
});

async function applyWechatStoragePath(automatic: boolean) {
  if (storagePathBusy) return;
  storagePathBusy = true;
  const ids = ["btn-wechat-path-browse", "btn-wechat-path-save", "btn-wechat-path-auto"];
  ids.forEach((id) => { $<HTMLButtonElement>(id).disabled = true; });
  try {
    if (automatic) {
      await invoke("reset_wechat_storage_path");
      if (cfg) cfg.wechat_storage_path = "";
    } else {
      const saved = await invoke<string>("set_wechat_storage_path", {
        path: $<HTMLInputElement>("wechat-storage-path").value,
      });
      if (cfg) cfg.wechat_storage_path = saved;
    }
    accountChosenManually = false;
    stopAutoRefresh();
    stopBackendWatch();
    loadGeneration++;
    await refreshWechatStoragePath();
    await autoDetect();
    const next = dbPath;
    if (accounts.some((a) => a.dbStorage === next)) selectAccount(next);
    toast(automatic ? "已恢复系统自动识别" : "微信存储路径已保存");
  } catch (e) {
    $("wechat-path-status").textContent = String(e);
    $("wechat-path-status").className = "hint err";
  } finally {
    storagePathBusy = false;
    ids.forEach((id) => { $<HTMLButtonElement>(id).disabled = false; });
  }
}

$("btn-wechat-path-save").addEventListener("click", () => void applyWechatStoragePath(false));

// 打开微信安装目录（看有哪些版本子目录）
$("btn-wechat-dir").addEventListener("click", async () => {
  try {
    const dir = await invoke<string>("open_weixin_dir");
    toast("已打开：" + dir);
  } catch (e) {
    toast("打开失败：" + e);
  }
});

// 路径诊断：列出所有候选存储根及各自状态
$("btn-wechat-path-diag").addEventListener("click", async () => {
  const box = document.getElementById("wechat-path-diag");
  if (!box) return;
  if (!box.classList.contains("hidden")) {
    box.classList.add("hidden");
    return;
  }
  box.textContent = "正在检查候选路径（全盘扫描可能需要几秒）…";
  box.classList.remove("hidden");
  try {
    const lines = await invoke<string[]>("diagnose_storage");
    box.textContent = lines.join(String.fromCharCode(10));
  } catch (e) {
    box.textContent = "诊断失败：" + e;
  }
});
$("btn-wechat-path-auto").addEventListener("click", () => void applyWechatStoragePath(true));

// ---------- 运行日志 ----------
interface LogInfoView { dir: string; file: string; size: number; level: string }

function fmtLogSize(n: number): string {
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KB`;
  return `${(n / 1024 / 1024).toFixed(1)} MB`;
}

async function refreshLogInfo() {
  try {
    const info = await invoke<LogInfoView>("get_log_info");
    $("log-path").textContent = `文件：${info.file}`;
    $("log-size").textContent = fmtLogSize(info.size);
    $<HTMLSelectElement>("log-level").value = info.level;
  } catch (e) {
    $("log-path").textContent = "日志信息读取失败：" + e;
  }
}

$("log-level").addEventListener("change", async () => {
  const lv = $<HTMLSelectElement>("log-level").value;
  try {
    await invoke<string>("set_log_level", { level: lv });
    if (cfg) cfg.log_level = lv;
    toast(`日志级别已切到 ${lv}`);
  } catch (e) {
    toast(String(e));
  }
});

$("btn-log-refresh").addEventListener("click", () => {
  void refreshLogInfo().then(() => toast("日志状态已刷新"));
});

$("btn-log-view").addEventListener("click", async () => {
  const pre = $("log-pre");
  if (!pre.classList.contains("hidden")) {
    pre.classList.add("hidden");
    return;
  }
  try {
    const text = await invoke<string>("read_log_tail", { lines: 200 });
    pre.textContent = text.trim() ? text : "（日志为空）";
    pre.classList.remove("hidden");
    pre.scrollTop = pre.scrollHeight;
  } catch (e) {
    toast(String(e));
  }
});

$("btn-log-open").addEventListener("click", () => {
  void invoke("open_log_dir").catch((e) => toast(String(e)));
});

$("btn-log-clear").addEventListener("click", async () => {
  const ok = await dialogConfirm("清空当前日志文件？已写入的内容不可恢复。", {
    title: "清空日志",
    kind: "warning",
  });
  if (!ok) return;
  try {
    await invoke("clear_log");
    $("log-pre").classList.add("hidden");
    await refreshLogInfo();
    toast("日志已清空");
  } catch (e) {
    toast(String(e));
  }
});

void refreshLogInfo();

document.getElementById("btn-guard-refresh")?.addEventListener("click", () => void refreshGuard());

// ---------- 环境扫描（诊断抓不到密钥的原因） ----------
interface EnvCheck { label: string; status: string; detail: string; }
interface EnvScanResult {
  checks: EnvCheck[]; conclusion: string; hints: string[];
  captured?: number; capturedDbs?: string[]; cachedValid?: number; dbTotal?: number;
}
const ENV_STATUS_TEXT: Record<string, string> = { ok: "正常", info: "信息", warn: "注意", fail: "异常" };

function renderEnvScan(r: EnvScanResult) {
  const box = document.getElementById("env-scan-result");
  if (!box) return;
  box.textContent = "";
  document.getElementById("env-scanning-line")?.remove();
  const head = document.createElement("div");
  head.className = "env-conclusion";
  const cap = typeof r.captured === "number" ? r.captured : 0;
  const cv = typeof r.cachedValid === "number" ? r.cachedValid : 0;
  const dt = typeof r.dbTotal === "number" ? r.dbTotal : 0;
  const capTxt = cap > 0
    ? ` · 本次抓到 ${cap} 个库并已写入缓存（可用 ${cv}/${dt}）`
    : dt > 0 ? ` · 密钥可用 ${cv}/${dt}` : "";
  head.textContent = "结论：" + r.conclusion + capTxt;
  box.appendChild(head);
  if (cap > 0 && r.capturedDbs?.length) {
    const dbLine = document.createElement("div");
    dbLine.className = "env-captured";
    dbLine.textContent = "已填充：" + r.capturedDbs.join("、");
    box.appendChild(dbLine);
  }
  for (const c of r.checks) {
    const row = document.createElement("div");
    row.className = "env-row env-" + c.status;
    const tag = document.createElement("span");
    tag.className = "env-tag";
    tag.textContent = (ENV_STATUS_TEXT[c.status] ?? c.status) + " · " + c.label;
    const detail = document.createElement("div");
    detail.className = "env-detail";
    detail.textContent = c.detail;
    row.appendChild(tag);
    row.appendChild(detail);
    box.appendChild(row);
  }
  if (r.hints.length) {
    const ul = document.createElement("ul");
    ul.className = "env-hints";
    for (const h of r.hints) {
      const li = document.createElement("li");
      // hint 里出现 http(s) 链接时渲染成可点击（如微信版本下载地址）
      const m = h.match(/https?:\/\/\S+/);
      if (m) {
        const idx = h.indexOf(m[0]);
        li.appendChild(document.createTextNode(h.slice(0, idx)));
        const a = document.createElement("a");
        a.href = "#";
        a.className = "env-link";
        a.textContent = m[0];
        a.addEventListener("click", (ev) => {
          ev.preventDefault();
          void invoke("open_url", { url: m[0] }).catch(() => window.open(m[0]));
        });
        li.appendChild(a);
        li.appendChild(document.createTextNode(h.slice(idx + m[0].length)));
      } else {
        li.textContent = h;
      }
      ul.appendChild(li);
    }
    box.appendChild(ul);
  }
}

// 环境扫描的抓取进度（实时显示扫描到哪一阶段）
(async () => {
  await listen<any>("env-scan-progress", (ev) => {
    const box = document.getElementById("env-scan-result");
    if (!box) return;
    const p = ev.payload || {};
    const pct = p.total ? Math.round((p.done / p.total) * 100) : 0;
    const mb = Math.round((p.done || 0) / 1048576);
    const tmb = Math.round((p.total || 0) / 1048576);
    const phase = p.phase === "fast" ? "快扫" : p.phase === "full" ? "细扫(private)" : p.phase === "deep" ? "全区域兜底" : p.phase || "";
    let line = document.getElementById("env-scanning-line");
    if (!line) {
      line = document.createElement("div");
      line.id = "env-scanning-line";
      line.className = "env-scanning";
      box.prepend(line);
    }
    line.textContent = phase.startsWith("done")
      ? `${phase}完成 · 已抓到 ${p.found ?? 0} 个库`
      : `${phase} ${pct}%（${mb}/${tmb}MB）· 已抓到 ${p.found ?? 0} 个库`;
  });
})();

// ---------- 密钥明文查看（设置页） ----------
interface KeyDetail { rel: string; keyHex: string; valid: boolean; }

async function toggleKeysDetail(): Promise<void> {
  const box = document.getElementById("keys-detail");
  const cnt = document.getElementById("keys-view-count");
  if (!box) return;
  if (!box.classList.contains("hidden")) {
    box.classList.add("hidden");
    if (cnt) cnt.textContent = "";
    return;
  }
  let list: KeyDetail[] = [];
  try {
    list = await invoke<KeyDetail[]>("list_keys_detail");
  } catch (e) {
    box.innerHTML = `<div class="hint">读取失败：${esc(String(e))}</div>`;
    box.classList.remove("hidden");
    return;
  }
  if (!list.length) {
    box.innerHTML = `<div class="hint">没有密钥缓存。先加载一次微信数据，或用上面的「扫描并抓取」。</div>`;
    box.classList.remove("hidden");
    if (cnt) cnt.textContent = "0 个库";
    return;
  }
  const validN = list.filter((k) => k.valid).length;
  box.innerHTML =
    `<div class="hint">共 ${list.length} 个库，验证通过 ${validN} 个。密钥为 32 字节 AES key（hex 显示），可复制用于外部工具。</div>` +
    `<table class="refine-table"><thead><tr><th>库</th><th>密钥（hex）</th><th>状态</th></tr></thead><tbody>` +
    list
      .map((k) => {
        const keyCell = k.keyHex
          ? `<code class="key-hex">${esc(k.keyHex)}</code>`
          : `<span class="hint">无缓存</span>`;
        const st = k.valid
          ? `<span class="badge ok">有效</span>`
          : k.keyHex
            ? `<span class="badge">未通过验证</span>`
            : `<span class="badge">缺失</span>`;
        return `<tr><td>${esc(k.rel)}</td><td>${keyCell}</td><td>${st}</td></tr>`;
      })
      .join("") +
    `</tbody></table>` +
    `<div class="order-actions"><button type="button" class="mini-btn" id="btn-keys-copy">复制全部（库=密钥）</button></div>`;
  box.classList.remove("hidden");
  if (cnt) cnt.textContent = `${validN}/${list.length} 有效`;
  document.getElementById("btn-keys-copy")?.addEventListener("click", () => {
    const txt = list.map((k) => `${k.rel}=${k.keyHex}`).join("\n");
    void navigator.clipboard.writeText(txt).then(() => toast(`已复制 ${list.length} 条密钥`));
  });
}

document.getElementById("btn-keys-view")?.addEventListener("click", () => void toggleKeysDetail());

document.getElementById("btn-env-scan")?.addEventListener("click", async () => {
  const btn = document.getElementById("btn-env-scan") as HTMLButtonElement | null;
  const box = document.getElementById("env-scan-result");
  if (btn) { btn.disabled = true; btn.textContent = "扫描并抓取中…"; }
  if (box) box.textContent = "正在检查环境并抓取缺失密钥（最多约 3 分钟）…";
  document.getElementById("env-scanning-line")?.remove();
  try {
    const r = await invoke<EnvScanResult>("env_scan", { capture: true });
    renderEnvScan(r);
    // 抓到新密钥：提示用户点「加载」走正常解密流程（自动触发太重，会全量解密）
    if ((r.captured ?? 0) > 0) {
      toast(`已自动填充 ${r.captured} 个库的密钥 → 点左上角「加载」即可解密`);
    }
  } catch (e) {
    if (box) box.textContent = "环境扫描失败：" + e;
  } finally {
    if (btn) { btn.disabled = false; btn.textContent = "开始扫描"; }
  }
});
document.getElementById("btn-lock-version")?.addEventListener("click", async () => {
  const ok = await dialogConfirm(
    "将执行：仅记录当前版本为基线。\n\n" +
      "只读微信安装目录，不改名 WeixinUpdate.exe、不建占位、不删文件、不碰 hosts；基线写入本应用配置目录。继续？",
    { title: "记录版本基线", kind: "info" }
  );
  if (!ok) return;
  try {
    const g = await invoke<VersionGuard>("lock_version");
    void renderGuard(g);
    await dialogMessage(
      `已记录 ${g.current ?? "当前版本"} 为基线\n更新器：${g.updaterDisabled ? "未发现 WeixinUpdate.exe" : "仍在（未改动）"}`,
      { title: "已记录基线", kind: "info" }
    );
  } catch (e) {
    await dialogMessage(String(e), { title: "锁定失败", kind: "error" });
  }
});


document.getElementById("btn-theme")?.addEventListener("click", (e) => {
  e.stopPropagation();
  toggleTheme();
});
// ---------- 无边框窗口控制 ----------
(() => {
  const appWin = getCurrentWindow();
  $("win-min").addEventListener("click", () => void appWin.minimize());
  $("win-max").addEventListener("click", () => void appWin.toggleMaximize());
  $("win-close").addEventListener("click", () => void appWin.close());
})();

// ---------- AI 侧栏拖拽调宽 ----------
(() => {
  const side = document.getElementById("ai-side");
  const handle = document.getElementById("ai-resize");
  if (!side || !handle) return;
  handle.addEventListener("mousedown", (e) => {
    e.preventDefault();
    const startX = (e as MouseEvent).clientX;
    const startW = side.getBoundingClientRect().width;
    side.classList.add("resizing");
    handle.classList.add("dragging");
    const onMove = (ev: MouseEvent) => {
      const w = Math.min(820, Math.max(320, startW - (ev.clientX - startX)));
      side.style.width = `${w}px`;
      side.style.maxWidth = `${w}px`;
    };
    const onUp = () => {
      document.removeEventListener("mousemove", onMove);
      document.removeEventListener("mouseup", onUp);
      document.body.style.cursor = "";
      side.classList.remove("resizing");
      handle.classList.remove("dragging");
    };
    document.body.style.cursor = "col-resize";
    document.addEventListener("mousemove", onMove);
    document.addEventListener("mouseup", onUp);
  });
})();
// 快捷键 Ctrl+Shift+T 也能切
document.addEventListener("keydown", (e) => {
  if (e.ctrlKey && e.shiftKey && (e.key === "T" || e.key === "t")) {
    e.preventDefault();
    toggleTheme();
  }
});
try {
  applyTheme((localStorage.getItem(THEME_KEY) as "dark" | "light") || "dark");
} catch {
  applyTheme("dark");
}

// ---------- 启动 ----------
loadSessionPrefs();
void (async () => {
  try {
    await invoke("lock_version");
  } catch {
    /* 无权限或找不到微信目录时忽略，设置页可手动重试 */
  }
  void refreshGuard();
  void renderVersionOverview();
})();
loadCfg().then(async () => {
  checkVersion(true);
  await ensureProgress();
  await autoDetect();
  if (dbPath) void load();
});

// ================= 订单助手（设置 + 关键词抓取清洗） =================
interface OrderRow {
  id: string; account: string; session_id: string; session_name: string;
  order_no: string; customer_name: string; phone: string; address: string;
  items: { name: string; spec: string; qty: number; price: number | null; source?: string }[];
  total_amount: number | null; delivery: string; note: string;
  source_msg_ids: number[]; source_time: number; status: string;
  confidence: number | null; ai_reason: string; trigger_keyword?: string; source: string; evidence?: string; version?: number;
  created_at: number; updated_at: number; confirmed_at: number | null;
}
interface OrderMsgView { local_id: number; time: string; sender: string; kind: string; body: string }
interface ReminderRow { kind: string; level: string; order_id: string; title: string; text: string; }

function currentAccount(): string {
  const p = (dbPath || "").replace(/\\/g, "/").replace(/\/+$/, "");
  const parts = p.split("/");
  return parts.length >= 2 ? parts[parts.length - 2] : "";
}

async function refreshReminders(): Promise<void> {
  try {
    const rs = await invoke<ReminderRow[]>("list_reminders", { account: currentAccount() || null });
    const badge = $("orders-tab-badge");
    badge.textContent = String(rs.length);
    badge.classList.toggle("hidden", rs.length === 0);
  } catch { /* ignore */ }
}

$("btn-open-orders").addEventListener("click", () => {
  $("orders-modal").classList.remove("hidden");
  orderDataShown = "";
  void loadOrderSettings();
  void refreshReminders();
  void refreshOrderData();
});
$("btn-close-orders").addEventListener("click", () => $("orders-modal").classList.add("hidden"));
document.addEventListener("keydown", (e) => {
  if (e.key === "Escape") {
    if (!$("extract-modal").classList.contains("hidden")) { $("extract-modal").classList.add("hidden"); return; }
    if (!$("orders-modal").classList.contains("hidden")) $("orders-modal").classList.add("hidden");
  }
});

// ================= 订单设置 =================
async function loadOrderSettings(): Promise<void> {
  try {
    const c = await invoke<any>("get_config");
    $<HTMLInputElement>("order-redact").checked = !!c.redact_enabled;
    $<HTMLInputElement>("order-followup-hours").value = String(c.order_followup_hours || 24);
    $<HTMLInputElement>("order-webhook").value = c.order_webhook || "";
    $<HTMLInputElement>("order-model").value = c.order_model || "";
    $<HTMLTextAreaElement>("order-keywords").value = c.order_keywords || "";
    $<HTMLTextAreaElement>("order-prompt").value = c.order_prompt || "";
    // 清洗模型候选：拉当前供应商的模型列表填 datalist
    try {
      const p = (c.providers || []).find((x: any) => x.id === c.active_provider) || (c.providers || [])[0];
      if (p) {
        const list = await invoke<string[]>("list_models", { provider: p });
        const dl = document.getElementById("order-model-list");
        if (dl && Array.isArray(list)) {
          dl.innerHTML = list.map((m) => `<option value="${String(m).replace(/"/g, "&quot;")}"></option>`).join("");
        }
      }
    } catch { /* 拉不到就只留手填 */ }
  } catch { /* ignore */ }
}

$("btn-order-settings-save").addEventListener("click", async () => {
  try {
    const c = await invoke<any>("get_config");
    c.redact_enabled = $<HTMLInputElement>("order-redact").checked;
    c.order_followup_hours = parseInt($<HTMLInputElement>("order-followup-hours").value, 10) || 24;
    c.order_webhook = $<HTMLInputElement>("order-webhook").value.trim();
    c.order_model = $<HTMLInputElement>("order-model").value.trim();
    c.order_keywords = $<HTMLTextAreaElement>("order-keywords").value.trim();
    c.order_prompt = $<HTMLTextAreaElement>("order-prompt").value;
    await invoke("save_config", { cfg: c });
    toast("订单设置已保存");
  } catch (e) { toast("保存失败：" + e); }
});

// ================= 应用锁 =================
async function refreshLockStatus(): Promise<void> {
  try {
    const on = await invoke<boolean>("lock_is_enabled");
    $("lock-status").textContent = on ? "应用锁已启用" : "应用锁未启用";
  } catch { /* ignore */ }
}

$("btn-lock-set").addEventListener("click", async () => {
  const pin = $<HTMLInputElement>("lock-pin").value.trim();
  if (pin.length < 4) { toast("PIN 至少 4 位"); return; }
  try {
    await invoke("lock_set_pin", { pin });
    $<HTMLInputElement>("lock-pin").value = "";
    toast("应用锁已启用");
    void refreshLockStatus();
  } catch (e) { toast("启用失败：" + e); }
});

$("btn-lock-clear").addEventListener("click", async () => {
  const pin = $<HTMLInputElement>("lock-pin").value.trim();
  if (!pin) { toast("先在输入框里填写当前 PIN"); return; }
  try {
    await invoke("lock_clear_pin", { pin });
    $<HTMLInputElement>("lock-pin").value = "";
    toast("应用锁已关闭");
    void refreshLockStatus();
  } catch (e) { toast("关闭失败：" + e); }
});

$("btn-lock-now").addEventListener("click", () => {
  $("lock-screen").classList.remove("hidden");
});

async function unlockWithPin(): Promise<void> {
  const input = $<HTMLInputElement>("lock-pin-input");
  const pin = input.value.trim();
  if (!pin) return;
  try {
    const ok = await invoke<boolean>("lock_verify_pin", { pin });
    if (ok) {
      $("lock-screen").classList.add("hidden");
      input.value = "";
      $("lock-error").textContent = "";
    } else {
      $("lock-error").textContent = "PIN 不正确";
    }
  } catch (e) {
    $("lock-error").textContent = String(e);
  }
}
$("lock-unlock-btn").addEventListener("click", () => void unlockWithPin());
$("lock-pin-input").addEventListener("keydown", (e) => {
  if ((e as KeyboardEvent).key === "Enter") void unlockWithPin();
});

async function initLock(): Promise<void> {
  try {
    const on = await invoke<boolean>("lock_is_enabled");
    if (on) $("lock-screen").classList.remove("hidden");
  } catch { /* ignore */ }
}
void initLock();
void refreshReminders();

// ================= 密钥通道：已弃用 Hook，一律内存扫描 =================
// 旧配置残留的 key_source=hook 在后端 config::load() 已迁移为 scan，前端不再需要切换 UI
void (async () => {
  try {
    const c = await invoke<any>("get_config");
    if (c.key_source === "hook") {
      c.key_source = "scan";
      await invoke("save_config", { cfg: c });
    }
  } catch { /* ignore */ }
})();


// ================= 订单抓取服务（启动 / 关闭 / 状态） =================
interface OrderServiceStatus {
  state: string; started_at: number | null; last_scan: number | null;
  drafts_total: number; scans: number; last_error: string; last_result: string;
}
const ORDER_SVC_TEXT: Record<string, string> = { stopped: "已停止", starting: "启动中…", running: "运行中", stopping: "关闭中…" };
function fmtSvcTime(ts: number | null): string {
  return ts ? new Date(ts * 1000).toLocaleTimeString("zh-CN", { hour12: false }) : "—";
}
function renderOrderService(s: OrderServiceStatus): void {
  const st = $("order-svc-state");
  st.textContent = ORDER_SVC_TEXT[s.state] ?? s.state;
  st.className = "badge " + (s.state === "running" ? "ok" : (s.state === "starting" || s.state === "stopping") ? "warn" : "");
  const bStart = $<HTMLButtonElement>("btn-order-svc-start");
  const bStop = $<HTMLButtonElement>("btn-order-svc-stop");
  bStart.disabled = s.state !== "stopped";
  bStop.disabled = !(s.state === "running" || s.state === "starting");
  bStart.textContent = s.state === "starting" ? "启动中…" : "启动";
  bStop.textContent = s.state === "stopping" ? "关闭中…" : "关闭";
  const parts: string[] = [];
  if (s.state === "running") {
    parts.push(`启动于 ${fmtSvcTime(s.started_at)}`);
    parts.push(`最近扫描 ${fmtSvcTime(s.last_scan)}`);
    parts.push(`共 ${s.scans} 轮 · 草稿 ${s.drafts_total} 条`);
    if (s.last_result) parts.push(s.last_result);
  }
  if (s.last_error) parts.push("错误：" + s.last_error);
  $("order-svc-detail").textContent = parts.join(" · ");
}
async function refreshOrderService(): Promise<void> {
  try { renderOrderService(await invoke<OrderServiceStatus>("orders_service_status")); } catch { /* ignore */ }
  void refreshOrderData();
}
$("btn-order-svc-start").addEventListener("click", async () => {
  if (!dbPath || !decDir) { toast("请先在「提炼」页加载微信账号"); return; }
  try {
    await invoke<OrderServiceStatus>("orders_service_start", { dbStorage: dbPath, decDir });
  } catch (e) {
    toast("启动失败：" + e);
  }
  await refreshOrderService();
});
$("btn-order-svc-stop").addEventListener("click", async () => {
  try {
    await invoke<OrderServiceStatus>("orders_service_stop");
  } catch (e) {
    toast("关闭失败：" + e);
  }
  await refreshOrderService();
});
window.setInterval(() => { void refreshOrderService(); }, 2000);
// 上次服务处于运行状态 → 应用重启后自动恢复启动
void (async () => {
  try {
    const c = await invoke<any>("get_config");
    if (c.order_auto && c.db_storage && c.decrypted_dir) {
      await invoke("orders_service_start", { dbStorage: c.db_storage, decDir: c.decrypted_dir }).catch(() => {});
    }
  } catch { /* ignore */ }
  void refreshOrderService();
})();

// ================= 抓取与清洗数据（订单助手右侧面板） =================
const ORDER_STATUS_TEXT: Record<string, string> = {
  pending_confirm: "待确认", confirmed: "已确认", awaiting_payment: "待收款",
  awaiting_ship: "待发货", shipped: "已发货", done: "完成", cancelled: "已取消", rejected: "已过滤",
};
let orderDataAll: OrderRow[] = [];
let orderDataShown = "";
let orderDataSel = "";

function fmtOrderTs(ts: number): string {
  return ts ? new Date(ts * 1000).toLocaleString("zh-CN", { hour12: false }) : "";
}

async function refreshOrderData(): Promise<void> {
  try {
    const rows = await invoke<OrderRow[]>("list_orders", {
      account: currentAccount() || null,
      status: null,
      query: null,
      sort: null,
      fromTs: null,
    });
    const sig = JSON.stringify(rows.map((r) => [r.id, r.status, r.updated_at, r.total_amount]));
    if (sig === orderDataShown) return; // 没变化不重绘
    orderDataShown = sig;
    orderDataAll = rows.slice(0, 200);
    renderOrderData();
  } catch { /* ignore */ }
}

function renderOrderData(): void {
  const box = $("order-data-list");
  $("order-multi-bar").classList.toggle("hidden", orderDataView !== "active");
  if (!orderDataSel) $("order-data-detail").classList.add("hidden");
  // 清理无效选择
  const active = orderDataAll.filter((o) => o.status !== "done" && o.status !== "cancelled" && o.status !== "rejected");
  const activeIds = new Set(active.map((o) => o.id));
  for (const id of Array.from(orderMultiSel)) if (!activeIds.has(id)) orderMultiSel.delete(id);

  if (orderDataView === "rejected") {
    const rej = orderDataAll.filter((o) => o.status === "rejected");
    if (!rej.length) {
      box.innerHTML = `<div class="hint">没有被过滤的记录。命中关键词但 AI 判定不是订单的对话会出现在这里。</div>`;
      return;
    }
    box.innerHTML = rej.map((o) => {
      const kws = orderHighlightKws(o);
      return `<div class="order-data-card history rejected ${o.id === orderDataSel ? "active" : ""} st-${esc(o.status)}" data-id="${esc(o.id)}">
        <div class="order-data-top"><b>${esc(o.customer_name || o.session_name)}</b><span class="order-status">已过滤</span></div>
        <div class="order-meta">${o.trigger_keyword ? `<span class="order-src kw">${esc(o.trigger_keyword)}</span>` : ""}<span class="order-no">${esc(o.order_no || "#" + o.id.slice(-6))}</span><span>${fmtOrderTs(o.updated_at)}</span></div>
        <div class="order-items">${highlightKws(o.ai_reason || "非订单", kws)}</div>
        <div class="order-data-actions">
          <button type="button" class="mini-btn order-extract-btn" data-id="${esc(o.id)}">提取</button>
          <button type="button" class="mini-btn order-regen-btn" data-id="${esc(o.id)}">重新分析</button>
        </div>
      </div>`;
    }).join("");
    box.querySelectorAll<HTMLElement>(".order-data-card").forEach((el) => {
      el.addEventListener("click", () => {
        orderDataSel = el.dataset.id || "";
        renderOrderData();
        void renderOrderDataDetail();
      });
    });
    box.querySelectorAll<HTMLButtonElement>(".order-extract-btn").forEach((b) => {
      b.addEventListener("click", (ev) => { ev.stopPropagation(); void openExtractSingle(b.dataset.id || ""); });
    });
    box.querySelectorAll<HTMLButtonElement>(".order-regen-btn").forEach((b) => {
      b.addEventListener("click", async (ev) => { ev.stopPropagation(); await regenerateOrder(b.dataset.id || ""); });
    });
    if (orderDataSel) void renderOrderDataDetail();
    return;
  }

  if (orderDataView === "history") {
    const hist = orderDataAll.filter((o) => o.status === "done" || o.status === "cancelled");
    if (!hist.length) {
      box.innerHTML = `<div class="hint">暂无历史记录。标记处理完成的会归档在这里。</div>`;
      return;
    }
    box.innerHTML = hist.map((o) => {
      const kws = orderHighlightKws(o);
      const amt = o.total_amount != null ? "¥" + Number(o.total_amount).toFixed(2) : "—";
      return `<div class="order-data-card history ${o.id === orderDataSel ? "active" : ""} st-${esc(o.status)}" data-id="${esc(o.id)}">
        <div class="order-data-top"><b>${esc(o.customer_name || o.session_name)}</b><span class="order-status">${ORDER_STATUS_TEXT[o.status] ?? esc(o.status)}</span></div>
        <div class="order-meta">${o.trigger_keyword ? `<span class="order-src kw">${esc(o.trigger_keyword)}</span>` : ""}<span class="order-no">${esc(o.order_no || "#" + o.id.slice(-6))}</span><span>完成 ${fmtOrderTs(o.updated_at)}</span></div>
        <div class="order-items">${highlightKws(o.ai_reason || "", kws)}</div>
        <div class="order-data-bottom"><span class="order-amount">${amt}</span></div>
        <div class="order-data-actions">
          <button type="button" class="mini-btn order-extract-btn" data-id="${esc(o.id)}">提取</button>
          <button type="button" class="mini-btn order-regen-btn" data-id="${esc(o.id)}">重新生成</button>
        </div>
      </div>`;
    }).join("");
    box.querySelectorAll<HTMLElement>(".order-data-card").forEach((el) => {
      el.addEventListener("click", () => {
        orderDataSel = el.dataset.id || "";
        renderOrderData();
        void renderOrderDataDetail();
      });
    });
    box.querySelectorAll<HTMLButtonElement>(".order-extract-btn").forEach((b) => {
      b.addEventListener("click", (ev) => {
        ev.stopPropagation();
        void openExtractSingle(b.dataset.id || "");
      });
    });
    box.querySelectorAll<HTMLButtonElement>(".order-regen-btn").forEach((b) => {
      b.addEventListener("click", async (ev) => {
        ev.stopPropagation();
        await regenerateOrder(b.dataset.id || "");
      });
    });
    if (orderDataSel) void renderOrderDataDetail();
    return;
  }

  if (!active.length) {
    box.innerHTML = `<div class="hint">暂无待处理订单。启动抓取服务后，命中关键词的对话会由 AI 判断是否订单：是订单的进入这里，非订单进「已过滤」。</div>`;
    updateMultiBar();
    return;
  }
  box.innerHTML = active.map((o) => {
    const amt = o.total_amount != null ? "¥" + Number(o.total_amount).toFixed(2) : "—";
    const kws = orderHighlightKws(o);
    const items = o.items.map((it) => `${highlightKws(it.name, kws)}${it.spec ? "(" + highlightKws(it.spec, kws) + ")" : ""}×${it.qty}`).join("、") || "（字段未抽出）";
    const kw = o.trigger_keyword ? `<span class="order-src kw">${esc(o.trigger_keyword)}</span>` : "";
    const checked = orderMultiSel.has(o.id);
    return `<div class="order-data-card ${o.id === orderDataSel ? "active" : ""} ${checked ? "checked" : ""} st-${esc(o.status)}" data-id="${esc(o.id)}">
      <div class="order-data-top"><label class="order-multi-check"><input type="checkbox" class="order-multi-cb" data-id="${esc(o.id)}" ${checked ? "checked" : ""} /></label><b>${esc(o.customer_name || o.session_name)}</b><span class="order-status">${ORDER_STATUS_TEXT[o.status] ?? esc(o.status)}</span></div>
      <div class="order-meta">${kw}<span class="order-no">${esc(o.order_no || "#" + o.id.slice(-6))}</span><span>${fmtOrderTs(o.created_at)}</span></div>
      <div class="order-items">${items}</div>
      <div class="order-data-bottom"><span class="order-amount">${amt}</span><span class="hint">${highlightKws(o.ai_reason || "", kws)}</span></div>
      <div class="order-data-actions">
        <button type="button" class="mini-btn order-extract-btn" data-id="${esc(o.id)}">提取</button>
        <button type="button" class="mini-btn order-done-btn" data-id="${esc(o.id)}">完成</button>
      </div>
    </div>`;
  }).join("");
  box.querySelectorAll<HTMLElement>(".order-data-card").forEach((el) => {
    el.addEventListener("click", () => {
      orderDataSel = el.dataset.id || "";
      renderOrderData();
      void renderOrderDataDetail();
    });
  });
  box.querySelectorAll<HTMLButtonElement>(".order-extract-btn").forEach((b) => {
    b.addEventListener("click", (ev) => {
      ev.stopPropagation();
      void openExtractSingle(b.dataset.id || "");
    });
  });
  box.querySelectorAll<HTMLButtonElement>(".order-done-btn").forEach((b) => {
    b.addEventListener("click", async (ev) => {
      ev.stopPropagation();
      await markOrdersDone([b.dataset.id || ""]);
    });
  });
  box.querySelectorAll<HTMLInputElement>(".order-multi-cb").forEach((cb) => {
    cb.addEventListener("click", (ev) => ev.stopPropagation());
    cb.addEventListener("change", () => {
      const id = cb.dataset.id || "";
      if (cb.checked) orderMultiSel.add(id);
      else orderMultiSel.delete(id);
      renderOrderData();
    });
  });
  updateMultiBar();
  if (orderDataSel) void renderOrderDataDetail();
}

// ================= 订单详情：订单明细表 + 版本切换（一次分析 = 一个版本） =================
interface OrderVersionView {
  version: number;
  created_at: number;
  is_current: boolean;
  status: string;
  data: string;
}
let detailVersion: number | null = null;
let detailOrderFor = "";

async function renderOrderDataDetail(): Promise<void> {
  const box = $("order-data-detail");
  const o = orderDataAll.find((x) => x.id === orderDataSel);
  if (!o) {
    box.classList.add("hidden");
    return;
  }
  box.classList.remove("hidden");
  if (detailOrderFor !== o.id) {
    detailOrderFor = o.id;
    detailVersion = null;
  }
  const kws = orderHighlightKws(o);
  let vers: OrderVersionView[] = [];
  try {
    vers = await invoke<OrderVersionView[]>("order_versions", { orderId: o.id });
  } catch { /* ignore */ }
  if (detailVersion != null && !vers.some((v) => v.version === detailVersion && !v.is_current)) {
    detailVersion = null;
  }
  const curView = vers.find((v) => v.is_current);
  const curVersion = curView ? curView.version : 1;

  const verBtns = vers.length
    ? `<div class="detail-vers">${vers
        .map((v) => {
          const active = detailVersion == null ? v.is_current : detailVersion === v.version;
          return `<button type="button" class="mini-btn ver-btn ${active ? "primary" : ""}" data-ver="${v.is_current ? "cur" : v.version}">v${v.version}${v.is_current ? "（当前）" : ""}</button>`;
        })
        .join("")}</div>`
    : "";

  const headRow = `<div class="detail-head-row">
    <div class="order-sub">${esc(o.customer_name || o.session_name)} · 订单明细 <span class="hint">（第 ${curVersion} 版 = 第 ${curVersion} 次分析）</span></div>
    ${verBtns}
    <span class="flex-spacer"></span>
    <button type="button" id="btn-detail-copy" class="mini-btn">复制明细</button>
  </div>`;

  let bodyHtml = "";
  let plainCopy = "";
  if (detailVersion != null) {
    const vv = vers.find((v) => v.version === detailVersion && !v.is_current);
    const parsed = vv ? parseLooseOrderJson(vv.data) : null;
    plainCopy = parsed ? orderPlainText(parsed) : vv ? vv.data : "";
    bodyHtml =
      `<div class="hint">历史版本 v${detailVersion}（只读快照，重新分析前的旧结果）</div>` +
      (parsed ? orderTableHtml(parsed, kws) : `<pre class="refine-raw-text">${esc(vv?.data || "无数据")}</pre>`) +
      `<div class="order-actions"><button type="button" class="mini-btn" id="ver-back-cur">返回当前版本 v${curVersion}</button></div>`;
  } else {
    const parsed = draftToParsed(o);
    plainCopy = orderPlainText(parsed);
    bodyHtml =
      orderTableHtml(parsed, kws) +
      `<div class="order-sub">抓取的原始消息</div><div id="odd-msgs" class="odd-msgs"><div class="hint">读取中…</div></div>`;
  }
  box.innerHTML = headRow + bodyHtml;

  box.querySelectorAll<HTMLButtonElement>(".ver-btn").forEach((b) => {
    b.addEventListener("click", () => {
      const v = b.dataset.ver || "cur";
      detailVersion = v === "cur" ? null : parseInt(v, 10);
      void renderOrderDataDetail();
    });
  });
  const back = document.getElementById("ver-back-cur");
  if (back) {
    back.addEventListener("click", () => {
      detailVersion = null;
      void renderOrderDataDetail();
    });
  }
  const copyBtn = document.getElementById("btn-detail-copy");
  if (copyBtn) {
    copyBtn.addEventListener("click", () => {
      if (!plainCopy) return;
      void navigator.clipboard.writeText(plainCopy).then(() => toast("已复制订单明细"));
    });
  }

  if (detailVersion == null) {
    try {
      const ms = await invoke<OrderMsgView[]>("order_messages", { orderId: o.id, decDir });
      const el = document.getElementById("odd-msgs");
      if (el) {
        el.innerHTML = ms.length
          ? ms.map((m) => `<div class="omsg"><span class="omsg-meta">${esc(m.time)} · ${esc(m.sender)}</span><div class="omsg-body">${highlightKws(m.body, kws)}</div></div>`).join("")
          : `<div class="hint">无来源消息</div>`;
      }
    } catch (e) {
      const el = document.getElementById("odd-msgs");
      if (el) el.textContent = "读取失败：" + e;
    }
  }
}


$("btn-order-data-refresh").addEventListener("click", () => { orderDataShown = ""; void refreshOrderData(); });


// ================= 提取消息弹窗（关键词标色 / 多选 / 复制 / 提炼 / 批量） =================
interface ExtractItem {
  key: string; // orderId:local_id
  orderId: string;
  orderName: string;
  msg: OrderMsgView;
}
let extractItems: ExtractItem[] = [];
let extractSel = new Set<string>();
let extractBatch = false;
let cfgKeywordsCache: string[] = [];

const DEFAULT_ORDER_KWS = ["下单", "订货", "订购", "要货", "拿货", "采购", "订单", "来一单", "要一箱", "要多少", "发货", "付款", "定金", "尾款"];

function escRe(s: string): string {
  return s.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
}

/// 转义 HTML 并把关键词用 <mark> 标色突出
function highlightKws(text: string, kws: string[]): string {
  let html = esc(text ?? "");
  const uniq = Array.from(new Set(kws.map((k) => (k || "").trim()).filter((k) => k && k !== "*")));
  uniq.sort((a, b) => b.length - a.length);
  for (const k of uniq) {
    const re = new RegExp(escRe(esc(k)), "gi");
    html = html.replace(re, (m) => `<mark class="kw-hl">${m}</mark>`);
  }
  return html;
}

async function loadCfgKeywords(): Promise<string[]> {
  try {
    const c = await invoke<any>("get_config");
    const raw = String(c.order_keywords || "");
    const list = raw.split(/[,，;；\r\n]/).map((s) => s.trim()).filter(Boolean);
    cfgKeywordsCache = list.length ? list : DEFAULT_ORDER_KWS;
  } catch {
    cfgKeywordsCache = DEFAULT_ORDER_KWS;
  }
  return cfgKeywordsCache;
}

function orderHighlightKws(o: OrderRow): string[] {
  const base = cfgKeywordsCache.length ? cfgKeywordsCache : DEFAULT_ORDER_KWS;
  const extra = o && o.trigger_keyword ? [o.trigger_keyword] : [];
  return Array.from(new Set([...extra, ...base]));
}

function orderKwsFor(orderId: string): string[] {
  const o = orderDataAll.find((x) => x.id === orderId);
  return o ? orderHighlightKws(o) : (cfgKeywordsCache.length ? cfgKeywordsCache : DEFAULT_ORDER_KWS);
}

function resetExtractModal(title: string, hintText = "读取中…"): void {
  $("extract-title").textContent = title;
  $("extract-result").classList.add("hidden");
  $("extract-result-text").textContent = "";
  $("extract-meta").textContent = "";
  $("extract-drafts").classList.add("hidden");
  $("extract-list").innerHTML = `<div class="extract-loading"><div class="spinner"></div><span id="extract-loading-text">${esc(hintText)}</span></div>`;
  $("extract-modal").classList.remove("hidden");
}

/// 单条草稿提取
async function openExtractSingle(orderId: string): Promise<void> {
  const o = orderDataAll.find((x) => x.id === orderId);
  if (!o) return;
  extractBatch = false;
  extractSel = new Set();
  await loadCfgKeywords();
  resetExtractModal("提取消息 · " + (o.customer_name || o.session_name));
  renderExtractDrafts([o]);
  const kwEl = $("extract-kw");
  if (o.trigger_keyword) {
    kwEl.textContent = o.trigger_keyword;
    kwEl.classList.remove("hidden");
  } else {
    kwEl.classList.add("hidden");
  }
  try {
    const ms = await invoke<OrderMsgView[]>("order_messages", { orderId, decDir });
    extractItems = ms.map((m) => ({
      key: `${orderId}:${m.local_id}`,
      orderId,
      orderName: o.customer_name || o.session_name,
      msg: m,
    }));
    extractSel = new Set(extractItems.map((it) => it.key));
  } catch (e) {
    extractItems = [];
    $("extract-list").innerHTML = `<div class="hint">读取失败：${esc(String(e))}</div>`;
    return;
  }
  renderExtractList();
}

/// 批量提取：勾选的多条草稿，合并它们的来源消息
async function openExtractBatch(ids: string[]): Promise<void> {
  const orders = orderDataAll.filter((o) => ids.includes(o.id));
  if (!orders.length) return;
  extractBatch = orders.length > 1;
  extractSel = new Set();
  await loadCfgKeywords();
  resetExtractModal(
    extractBatch ? `批量提取 · ${orders.length} 条草稿` : "提取消息 · " + (orders[0].customer_name || orders[0].session_name),
    `正在读取 ${orders.length} 条草稿的消息…`
  );
  $("extract-kw").classList.add("hidden");
  renderExtractDrafts(orders);
  const items: ExtractItem[] = [];
  let readDone = 0;
  for (const o of orders) {
    try {
      const ms = await invoke<OrderMsgView[]>("order_messages", { orderId: o.id, decDir });
      for (const m of ms) {
        items.push({
          key: `${o.id}:${m.local_id}`,
          orderId: o.id,
          orderName: o.customer_name || o.session_name,
          msg: m,
        });
      }
    } catch { /* skip this order */ }
    readDone += 1;
    const lt = document.getElementById("extract-loading-text");
    if (lt) lt.textContent = `正在读取 ${readDone}/${orders.length}：${o.customer_name || o.session_name}`;
  }
  extractItems = items;
  renderExtractList();
}

function renderExtractList(): void {
  const box = $("extract-list");
  if (!extractItems.length) {
    box.innerHTML = `<div class="hint">没有可提取的消息（来源消息可能已被清理）。</div>`;
    $("extract-meta").textContent = "";
    return;
  }
  const keepScroll = box.scrollTop;
  $("extract-meta").textContent = `共 ${extractItems.length} 条，已选 ${extractSel.size} 条`;
  box.innerHTML = extractItems.map((it) => {
    const kws = orderKwsFor(it.orderId);
    const checked = extractSel.has(it.key);
    const src = extractBatch ? `<span class="extract-src">${esc(it.orderName)}</span>` : "";
    return `<label class="extract-item ${checked ? "checked" : ""}">
      <input type="checkbox" class="extract-check" data-key="${esc(it.key)}" ${checked ? "checked" : ""} />
      <div class="extract-body">
        <div class="omsg-meta">${src}${esc(it.msg.time)} · ${esc(it.msg.sender)}${it.msg.kind ? " · " + esc(it.msg.kind) : ""}</div>
        <div class="omsg-body">${highlightKws(it.msg.body, kws)}</div>
      </div>
    </label>`;
  }).join("");
  box.scrollTop = keepScroll;
  box.querySelectorAll<HTMLInputElement>(".extract-check").forEach((cb) => {
    cb.addEventListener("change", () => {
      const key = cb.dataset.key || "";
      if (cb.checked) extractSel.add(key);
      else extractSel.delete(key);
      renderExtractList();
    });
  });
}

function extractCopyText(): string {
  const picked = extractItems.filter((it) => extractSel.has(it.key));
  if (!picked.length) return "";
  return picked
    .map((it) => (extractBatch ? `[${it.orderName}] ` : "") + `[${it.msg.time}] ${it.msg.sender}: ${it.msg.body}`)
    .join("\n");
}

$("btn-extract-all").addEventListener("click", () => {
  if (extractSel.size === extractItems.length) extractSel.clear();
  else extractItems.forEach((it) => extractSel.add(it.key));
  renderExtractList();
});

$("btn-extract-copy").addEventListener("click", () => {
  const text = extractCopyText();
  if (!text) { toast("请先勾选消息"); return; }
  void navigator.clipboard.writeText(text).then(() => toast(`已复制 ${extractSel.size} 条消息`));
});

// ---------- 订单提炼进度（真实阶段 + 动画；弹窗内 + 全局悬浮两种形态） ----------
const XB_STEP_ORDER = ["read", "attach", "image", "voice", "ai"];

function xbProgressShow(text: string, pct: number): void {
  const box = $("extract-progress");
  if (!box) return;
  box.classList.remove("hidden");
  $("extract-progress-text").textContent = text;
  const p = Math.max(0, Math.min(100, pct));
  $("extract-progress-pct").textContent = Math.round(p) + "%";
  const bar = $("extract-progress-bar");
  bar.style.width = p + "%";
}

function xbProgressSteps(phase: string): void {
  const idx = XB_STEP_ORDER.indexOf(phase);
  document.querySelectorAll<HTMLElement>("#extract-progress .xb-step").forEach((el) => {
    const s = el.dataset.step || "";
    const i = XB_STEP_ORDER.indexOf(s);
    el.classList.toggle("active", i === idx);
    el.classList.toggle("done", idx >= 0 && i < idx);
  });
}

function xbProgressHide(): void {
  $("extract-progress")?.classList.add("hidden");
}

function xbProgressLog(text: string): void {
  const box = document.getElementById("extract-progress-log");
  if (!box) return;
  box.querySelectorAll(".xb-log-line.latest").forEach((el) => el.classList.remove("latest"));
  const line = document.createElement("div");
  line.className = "xb-log-line latest";
  const t = new Date();
  const hh = String(t.getHours()).padStart(2, "0");
  const mm = String(t.getMinutes()).padStart(2, "0");
  const ss = String(t.getSeconds()).padStart(2, "0");
  line.innerHTML = `<span class="xb-log-dot"></span><span class="xb-log-time">${hh}:${mm}:${ss}</span><span class="xb-log-msg"></span>`;
  line.querySelector(".xb-log-msg")!.textContent = text;
  box.appendChild(line);
  box.scrollTop = box.scrollHeight;
}

// 全局悬浮进度（重新生成等没有弹窗的场景）
let gfHideTimer = 0;
function gfProgressShow(text: string, pct: number): void {
  let el = document.getElementById("gf-progress");
  if (!el) {
    el = document.createElement("div");
    el.id = "gf-progress";
    el.className = "gf-progress";
    el.innerHTML =
      `<div class="gf-progress-top"><span class="gf-progress-text"></span><span class="gf-progress-pct"></span></div>` +
      `<div class="gf-progress-track"><div class="gf-progress-bar"></div></div>`;
    document.body.appendChild(el);
  }
  window.clearTimeout(gfHideTimer);
  el.classList.add("show");
  el.querySelector(".gf-progress-text")!.textContent = text;
  const p = Math.max(0, Math.min(100, pct));
  el.querySelector(".gf-progress-pct")!.textContent = Math.round(p) + "%";
  (el.querySelector(".gf-progress-bar") as HTMLElement).style.width = p + "%";
}
function gfProgressHideSoon(delay: number): void {
  gfHideTimer = window.setTimeout(() => {
    document.getElementById("gf-progress")?.classList.remove("show");
  }, delay);
}

(async () => {
  await listen<any>("order-refine-progress", (ev) => {
    const p = ev.payload || {};
    const phase: string = p.phase || "";
    const done = typeof p.done === "number" ? p.done : 0;
    const text = String(p.text || "处理中…");
    const modalOpen = !$("extract-modal").classList.contains("hidden");
    if (phase === "done") {
      if (modalOpen) {
        xbProgressSteps("ai");
        xbProgressShow(text, 100);
        document.querySelectorAll<HTMLElement>("#extract-progress .xb-step").forEach((el) => {
          el.classList.add("done");
          el.classList.remove("active");
        });
        setTimeout(() => xbProgressHide(), 900);
      } else {
        gfProgressShow(text, 100);
        gfProgressHideSoon(900);
      }
      return;
    }
    if (modalOpen) {
      xbProgressSteps(phase);
      xbProgressShow(text, done);
      xbProgressLog(text);
    } else {
      gfProgressShow(text, done);
    }
  });
})();

$("btn-extract-refine").addEventListener("click", async () => {
  let picked = extractItems.filter((it) => extractSel.has(it.key));
  if (!picked.length) picked = extractItems.slice(); // 未勾选 → 提炼弹窗里全部消息
  if (!picked.length) { toast("没有可提炼的消息"); return; }
  // 按来源订单分组（提炼命令按订单取消息）
  const groups = new Map<string, { name: string; ids: number[] }>();
  for (const it of picked) {
    let g = groups.get(it.orderId);
    if (!g) { g = { name: it.orderName, ids: [] }; groups.set(it.orderId, g); }
    g.ids.push(it.msg.local_id);
  }
  const btn = $<HTMLButtonElement>("btn-extract-refine");
  btn.disabled = true;
  btn.textContent = "提炼中…";
  btn.classList.add("busy");
  $("extract-result").classList.remove("hidden");
  $("extract-result-text").textContent = "";
  const logBox = document.getElementById("extract-progress-log");
  if (logBox) logBox.innerHTML = "";
  xbProgressShow("正在准备…", 0);
  xbProgressSteps("read");
  try {
    const parts: string[] = [];
    let gi = 0;
    for (const [orderId, g] of Array.from(groups.entries())) {
      gi++;
      if (groups.size > 1) {
        $("extract-progress-text").textContent = `第 ${gi}/${groups.size} 个订单：${g.name}`;
      }
      const text = await invoke<string>("refine_order_messages", {
        orderId,
        decDir,
        dbStorage: dbPath || null,
        messageIds: g.ids,
        providerId: null,
      });
      parts.push(groups.size > 1 ? `=== ${g.name} ===\n${text}` : text);
    }
    renderRefineParts(parts, extractItems[0]?.orderId || "");
  } catch (e) {
    $("extract-result-text").textContent = "提炼失败：" + e;
    xbProgressShow("提炼失败", 100);
    xbProgressSteps("");
  } finally {
    btn.disabled = false;
    btn.textContent = "提炼选中";
    btn.classList.remove("busy");
  }
});

$("btn-extract-result-copy").addEventListener("click", () => {
  const text = lastRefineText || $("extract-result-text").textContent || "";
  if (!text) return;
  void navigator.clipboard.writeText(text).then(() => toast("已复制提炼结果"));
});

$("btn-extract-close").addEventListener("click", () => $("extract-modal").classList.add("hidden"));


// ================= 右侧数据：多选 / 标记完成 / 历史记录 =================
let orderDataView: "active" | "history" | "rejected" = "active";
let orderMultiSel = new Set<string>();

function updateMultiBar(): void {
  const count = orderMultiSel.size;
  $("order-multi-count").textContent = count ? `已选 ${count} 条` : "";
  const act = orderDataAll.filter((o) => o.status !== "done" && o.status !== "cancelled" && o.status !== "rejected");
  const allBox = $<HTMLInputElement>("order-multi-all");
  allBox.checked = act.length > 0 && count === act.length;
  const btn = $<HTMLButtonElement>("btn-orders-complete");
  btn.disabled = count === 0;
  btn.textContent = count ? `标记完成（${count}）` : "标记完成";
  const bExt = $<HTMLButtonElement>("btn-extract-selected");
  bExt.disabled = count === 0;
  bExt.textContent = count ? `批量提取（${count}）` : "批量提取";
}

async function markOrdersDone(ids: string[]): Promise<void> {
  const list = ids.filter(Boolean);
  if (!list.length) return;
  try {
    await invoke<number>("complete_orders", { ids: list });
    for (const id of list) orderMultiSel.delete(id);
    orderDataShown = "";
    if (orderDataSel && list.includes(orderDataSel)) orderDataSel = "";
    await refreshOrderData();
    toast(`已标记处理完成 ${list.length} 条`);
  } catch (e) {
    toast("标记失败：" + e);
  }
}

function switchOrderDataView(v: "active" | "history" | "rejected"): void {
  orderDataView = v;
  $("order-data-tab-active").classList.toggle("active", v === "active");
  $("order-data-tab-history").classList.toggle("active", v === "history");
  $("order-data-tab-rejected").classList.toggle("active", v === "rejected");
  renderOrderData();
}

$("order-data-tab-active").addEventListener("click", () => switchOrderDataView("active"));
$("order-data-tab-history").addEventListener("click", () => switchOrderDataView("history"));
$("order-data-tab-rejected").addEventListener("click", () => switchOrderDataView("rejected"));
$("order-multi-all").addEventListener("change", (ev) => {
  const on = (ev.target as HTMLInputElement).checked;
  const act = orderDataAll.filter((o) => o.status !== "done" && o.status !== "cancelled" && o.status !== "rejected");
  if (on) act.forEach((o) => orderMultiSel.add(o.id));
  else orderMultiSel.clear();
  renderOrderData();
});
$("btn-orders-complete").addEventListener("click", () => void markOrdersDone(Array.from(orderMultiSel)));

$("btn-extract-selected").addEventListener("click", () => void openExtractBatch(Array.from(orderMultiSel)));


function extractDraftLine(o: OrderRow): string {
  const parts: string[] = [];
  if (o.trigger_keyword) parts.push("触发词「" + o.trigger_keyword + "」");
  if (o.items.length) parts.push(o.items.map((it) => `${it.name}${it.spec ? "(" + it.spec + ")" : ""}×${it.qty}`).join("、"));
  if (o.total_amount != null) parts.push("¥" + Number(o.total_amount).toFixed(2));
  if (o.ai_reason) parts.push(o.ai_reason);
  return parts.join(" · ") || "（未提炼出字段）";
}



// ================= 提炼结果 / 订单明细：一次分析 = 一个版本；最后一列 = 原文件出处 =================
interface ParsedOrderItemView { name: string; spec: string; qty: number; price: number | null; source: string; }
interface ParsedOrderView {
  customer_name: string; phone: string; address: string; delivery: string;
  note: string; summary: string; total_amount: number | null;
  items: ParsedOrderItemView[];
  evidence: { field: string; source: string }[];
}

function parseLooseOrderJson(text: string): ParsedOrderView | null {
  const t = (text || "").trim();
  const s = t.indexOf("{");
  const e = t.lastIndexOf("}");
  if (s < 0 || e <= s) return null;
  try {
    const v = JSON.parse(t.slice(s, e + 1));
    const o = v && typeof v === "object" && v.order ? v.order : v;
    if (!o || typeof o !== "object") return null;
    const pickStr = (keys: string[]): string => {
      for (const k of keys) {
        const x = (o as any)[k];
        if (typeof x === "string" && x.trim()) return x.trim();
      }
      return "";
    };
    const pickNum = (keys: string[]): number | null => {
      for (const k of keys) {
        const x = (o as any)[k];
        if (typeof x === "number") return x;
        if (typeof x === "string" && x.trim() !== "" && !Number.isNaN(Number(x))) return Number(x);
      }
      return null;
    };
    const arr = (o as any).items ?? (o as any).goods ?? (o as any)["商品"] ?? (o as any)["商品明细"];
    const items: ParsedOrderItemView[] = Array.isArray(arr)
      ? arr
          .map((it: any) => ({
            name: String(it?.name ?? it?.["商品"] ?? it?.["名称"] ?? "").trim(),
            spec: String(it?.spec ?? it?.["规格"] ?? "").trim(),
            qty: Number(it?.qty ?? it?.["数量"] ?? 0) || 0,
            price: (it?.price ?? it?.["单价"]) == null ? null : Number(it?.price ?? it?.["单价"]) || 0,
            source: String(it?.source ?? it?.["来源"] ?? "").trim(),
          }))
          .filter((it: ParsedOrderItemView) => !!it.name)
      : [];
    const evArr = Array.isArray((v as any).evidence) ? (v as any).evidence : Array.isArray((o as any).evidence) ? (o as any).evidence : [];
    const evidence = evArr
      .map((e: any) => ({
        field: String(e?.field ?? e?.["字段"] ?? "").trim(),
        source: String(e?.source ?? e?.["来源"] ?? "").trim(),
      }))
      .filter((e: { field: string; source: string }) => e.field || e.source);
    return {
      customer_name: pickStr(["customer_name", "customer", "客户", "客户名称", "客户名"]),
      phone: pickStr(["phone", "tel", "电话", "联系电话", "手机"]),
      address: pickStr(["address", "地址", "收货地址"]),
      delivery: pickStr(["delivery", "交期", "交货期", "发货时间"]),
      note: pickStr(["note", "remark", "备注"]),
      summary: pickStr(["summary", "摘要", "总结"]),
      total_amount: pickNum(["total_amount", "total", "总金额", "金额"]),
      items,
      evidence,
    };
  } catch {
    return null;
  }
}

function draftToParsed(o: OrderRow): ParsedOrderView {
  let evidence: { field: string; source: string }[] = [];
  try {
    const ev = o.evidence ? JSON.parse(o.evidence) : [];
    if (Array.isArray(ev)) {
      evidence = ev
        .map((e: any) => ({ field: String(e?.field ?? "").trim(), source: String(e?.source ?? "").trim() }))
        .filter((e: { field: string; source: string }) => e.field || e.source);
    }
  } catch { /* ignore */ }
  return {
    customer_name: o.customer_name || o.session_name,
    phone: o.phone,
    address: o.address,
    delivery: o.delivery,
    note: o.note,
    summary: o.ai_reason || "",
    total_amount: o.total_amount,
    items: o.items.map((it) => ({ name: it.name, spec: it.spec, qty: it.qty, price: it.price, source: it.source || "" })),
    evidence,
  };
}

function orderSum(items: ParsedOrderItemView[]): number | null {
  let sum = 0;
  let any = false;
  for (const it of items) {
    if (it.price != null) {
      sum += it.qty * it.price;
      any = true;
    }
  }
  return any ? Math.round(sum * 100) / 100 : null;
}

/// 订单明细一张表：商品 | 规格 | 数量 | 单价 | 小计 | 原文件出处（最后一列）
function itemsTableHtml(items: ParsedOrderItemView[], kws: string[]): string {
  if (!items.length) return `<div class="hint">未抽出商品明细</div>`;
  return `<table class="refine-table"><thead><tr><th>商品</th><th>规格</th><th class="num">数量</th><th class="num">单价</th><th class="num">小计</th><th>原文件出处</th></tr></thead><tbody>${items
    .map((it) => {
      const sub = it.price != null ? "¥" + (it.qty * it.price).toFixed(2) : "—";
      return `<tr><td>${highlightKws(it.name, kws)}</td><td>${highlightKws(it.spec || "—", kws)}</td><td class="num">${it.qty}</td><td class="num">${it.price != null ? "¥" + it.price : "—"}</td><td class="num">${sub}</td><td class="src-cell">${esc(it.source || "未标注出处")}</td></tr>`;
    })
    .join("")}</tbody></table>`;
}

function orderTableHtml(o: ParsedOrderView, kws: string[]): string {
  let html = itemsTableHtml(o.items, kws);
  const sum = orderSum(o.items);
  if (sum != null) html += `<div class="order-sum-line">明细小计合计：¥${sum.toFixed(2)}</div>`;
  const fields: [string, string][] = [];
  if (o.customer_name) fields.push(["客户", esc(o.customer_name)]);
  if (o.phone) fields.push(["电话", esc(o.phone)]);
  if (o.address) fields.push(["地址", esc(o.address)]);
  if (o.delivery) fields.push(["交期", esc(o.delivery)]);
  if (o.total_amount != null) fields.push(["总金额", "¥" + Number(o.total_amount).toFixed(2)]);
  if (o.note) fields.push(["备注", highlightKws(o.note, kws)]);
  if (o.summary) fields.push(["摘要", highlightKws(o.summary, kws)]);
  if (fields.length) {
    html += `<div class="refine-fields">${fields
      .map(([k, v]) => `<div class="refine-field"><span class="rf-label">${k}</span><span class="rf-value">${v}</span></div>`)
      .join("")}</div>`;
  }
  if (o.evidence.length) {
    html += `<div class="refine-evidence"><div class="re-title">数据来源</div><table class="refine-table"><thead><tr><th>字段</th><th>来源</th></tr></thead><tbody>${o.evidence
      .map((e) => `<tr><td>${esc(e.field || "—")}</td><td>${esc(e.source || "—")}</td></tr>`)
      .join("")}</tbody></table></div>`;
  }
  return html;
}

function orderPlainText(o: ParsedOrderView): string {
  const lines: string[] = [];
  if (o.items.length) {
    lines.push("商品 | 规格 | 数量 | 单价 | 小计 | 原文件出处");
    for (const it of o.items) {
      const sub = it.price != null ? "¥" + (it.qty * it.price).toFixed(2) : "—";
      lines.push(`${it.name} | ${it.spec || "—"} | ${it.qty} | ${it.price != null ? "¥" + it.price : "—"} | ${sub} | ${it.source || "未标注出处"}`);
    }
  } else {
    lines.push("（未抽出商品明细）");
  }
  const sum = orderSum(o.items);
  if (sum != null) lines.push(`明细小计合计：¥${sum.toFixed(2)}`);
  const kv: [string, string][] = [];
  if (o.customer_name) kv.push(["客户", o.customer_name]);
  if (o.phone) kv.push(["电话", o.phone]);
  if (o.address) kv.push(["地址", o.address]);
  if (o.delivery) kv.push(["交期", o.delivery]);
  if (o.total_amount != null) kv.push(["总金额", "¥" + Number(o.total_amount).toFixed(2)]);
  if (o.note) kv.push(["备注", o.note]);
  if (o.summary) kv.push(["摘要", o.summary]);
  if (kv.length) lines.push("");
  for (const [k, v] of kv) lines.push(`${k}：${v}`);
  if (o.evidence.length) {
    lines.push("");
    lines.push("【数据来源】");
    for (const e of o.evidence) lines.push(`${e.field}：${e.source}`);
  }
  return lines.join("\n");
}

/// 提炼结果：一次分析 = 一个版本（parts 每段一个版本）
function renderRefineParts(parts: string[], orderId: string): void {
  const box = $("extract-result-text");
  const kws = orderId ? orderKwsFor(orderId) : cfgKeywordsCache;
  const parsedParts = parts.map((p) => parseLooseOrderJson(p));
  lastRefineText = parsedParts
    .map((o, i) => `第 ${i + 1} 版\n` + (o ? orderPlainText(o) : parts[i]))
    .join("\n\n");
  box.innerHTML = parts
    .map((p, i) => {
      const parsed = parsedParts[i];
      const titleMatch = p.match(/^=== (.*?) ===\r?\n/);
      const who = titleMatch ? `<span class="refine-ver-who">${esc(titleMatch[1])}</span>` : "";
      const head = `<div class="refine-part-head"><span class="refine-version">第 ${i + 1} 版</span>${who}<span class="hint">本次分析</span><span class="flex-spacer"></span><button type="button" class="mini-btn rg-copy" data-pi="${i}">复制本版</button></div>`;
      if (!parsed) {
        return `<div class="refine-part">${head}<pre class="refine-raw-text">${esc(p)}</pre></div>`;
      }
      return `<div class="refine-part">${head}${orderTableHtml(parsed, kws)}<details class="refine-raw"><summary>查看原始 JSON</summary><pre>${esc(p)}</pre></details></div>`;
    })
    .join("");
  box.querySelectorAll<HTMLButtonElement>(".rg-copy").forEach((b) => {
    const pi = parseInt(b.dataset.pi || "0", 10);
    b.addEventListener("click", (ev) => {
      ev.stopPropagation();
      const o = parsedParts[pi];
      const txt = `第 ${pi + 1} 版\n` + (o ? orderPlainText(o) : parts[pi]);
      void navigator.clipboard.writeText(txt).then(() => toast(`已复制第 ${pi + 1} 版`));
    });
  });
  const resBox = $("extract-result");
  if (resBox) resBox.scrollIntoView({ block: "nearest" });
}

// 提取弹窗顶部不再重复展示整份草稿结果（避免遮挡消息列表）
function renderExtractDrafts(_orders: OrderRow[]): void {
  const box = $("extract-drafts");
  if (box) box.classList.add("hidden");
}
// ================= 历史记录：重新生成 =================
async function regenerateOrder(id: string): Promise<void> {
  if (!id) return;
  let regenBtn: HTMLButtonElement | null = null;
  let oldLabel = "";
  try {
    // 重新生成期间接管触发它的按钮：转圈 + 禁用，防重复点击
    const active = document.activeElement as HTMLButtonElement | null;
    if (active && active.tagName === "BUTTON") {
      regenBtn = active;
      oldLabel = regenBtn.textContent || "";
      regenBtn.disabled = true;
      regenBtn.classList.add("busy");
      regenBtn.textContent = "重新生成中…";
    }
    gfProgressShow("正在重新生成…", 2);
    const res = await invoke<OrderRow>("regenerate_order", {
      orderId: id,
      decDir,
      dbStorage: dbPath || null,
      providerId: null,
    });
    orderDataShown = "";
    orderMultiSel.clear();
    orderDataSel = id;
    if (res.status === "rejected") {
      toast("重新分析：判定为非订单，已放入「已过滤」");
      switchOrderDataView("rejected");
    } else {
      toast("已重新生成，已回到待确认");
      switchOrderDataView("active");
    }
    await refreshOrderData();
  } catch (e) {
    toast("重新生成失败：" + e);
  } finally {
    if (regenBtn) {
      regenBtn.disabled = false;
      regenBtn.classList.remove("busy");
      regenBtn.textContent = oldLabel;
    }
  }
}

let lastRefineText = "";
