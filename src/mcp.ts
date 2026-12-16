import { invoke } from "@tauri-apps/api/core";
import { confirm } from "@tauri-apps/plugin-dialog";

interface Options { enabled: boolean; port: number; origins: string[] }
interface Status { options: Options; running: boolean; shared: boolean; error: string | null }

const el = <T extends HTMLElement = HTMLElement>(id: string) => document.getElementById(id) as T;
const button = (name: string) => el<HTMLButtonElement>(`mcp-${name}`);

function webExample(base: string) {
  return `// 在设置里添加当前网页的 location.origin，并保存。不要把令牌写入网页源码。
(async () => {
  const token = window.prompt("请输入微信 AI 提炼访问令牌");
  if (!token?.trim()) return;
  const response = await fetch("${base}/api/refine", {
    method: "POST",
    headers: { "Content-Type": "application/json", Authorization: "Bearer " + token.trim() },
    body: JSON.stringify({ text: "小王周五提交报告，小陈负责复核。", extra_prompt: "整理待办事项" })
  });
  const data = await response.json();
  if (!response.ok) throw new Error(data.error || "HTTP " + response.status);
  console.log(data.text);
})().catch(console.error);`;
}

export function initMcp(copy: (value: string) => Promise<boolean>, toast: (message: string) => void) {
  const port = el<HTMLInputElement>("mcp-port");
  const origins = el<HTMLTextAreaElement>("mcp-origins");
  const badge = el("mcp-status");
  const message = el("mcp-message");
  const toggle = button("toggle");
  let state: Status | undefined;
  let busy = false;
  const base = () => `http://127.0.0.1:${state!.options.port}`;
  const changed = () => state && (port.valueAsNumber !== state.options.port || origins.value !== state.options.origins.join("\n"));

  function report(text: string) {
    message.textContent = text;
    message.classList.toggle("hidden", !text);
  }

  function controls() {
    const locked = busy || !state;
    port.disabled = origins.disabled = toggle.disabled = locked;
    const failedStart = !!state?.options.enabled && !state.running;
    button("save").textContent = failedStart && !changed() ? "取消自动启动" : "保存更改";
    button("save").disabled = locked || (!changed() && !failedStart);
    for (const name of ["address", "config", "token", "rotate", "example"]) {
      button(name).disabled = busy || !state?.running || !!changed();
    }
    button("revoke").disabled = busy;
    button("share").disabled = busy || !state?.running || el<HTMLButtonElement>("btn-ai-copy").disabled;
  }

  function render(next: Status, fill = true) {
    state = next;
    if (fill) {
      port.value = String(next.options.port);
      origins.value = next.options.origins.join("\n");
    }
    badge.textContent = next.running ? "运行中" : next.error ? "启动失败" : "已关闭";
    badge.className = "badge" + (next.running ? " ok" : next.error ? " err" : "");
    toggle.textContent = next.running ? "停止服务" : "启动服务";
    toggle.className = next.running ? "warn" : "primary";
    el("mcp-endpoint").textContent = `${base()}/mcp`;
    button("share").classList.toggle("hidden", !next.running);
    button("revoke").classList.toggle("hidden", !next.shared);
    el("mcp-sharing").textContent = next.shared
      ? "已共享一份提炼结果。切换会话不会更新它。停止服务、修改访问设置或退出时会清空。"
      : "提炼完成后，点右侧「共享结果」可供外部读取这一份摘要。";
    report(next.error || "");
    controls();
  }

  async function run(action: () => Promise<void>) {
    if (busy) return;
    busy = true;
    controls();
    try { await action(); }
    catch (err) {
      if (!state) badge.textContent = "读取失败";
      report(String(err));
      toast(String(err));
    } finally {
      busy = false;
      controls();
    }
  }

  async function apply(action: "toggle" | "save" | "rotate") {
    if (!state) return;
    const stop = action === "toggle" && state.running;
    const rotate = action === "rotate";
    if (rotate && !await confirm("旧令牌会立即失效，共享结果也会清空。确定重置吗？", { title: "重置访问令牌", kind: "warning" })) return;
    if (!stop && !rotate && !port.checkValidity()) throw new Error("端口应为 1024 到 65535 之间的整数");
    const options: Options = stop || rotate ? { ...state.options, enabled: !stop } : {
      enabled: action === "toggle" || state.running,
      port: port.valueAsNumber,
      origins: origins.value.split("\n").map(x => x.trim()).filter(Boolean),
    };
    const next = await invoke<Status>("mcp_apply", { options, rotate });
    render(next, !stop);
    toast(rotate ? "令牌已重置，请重新复制" : stop ? "已停止服务" : action === "save" ? "MCP 设置已保存" : "MCP 服务已启动");
  }

  async function copyFor(action: string) {
    let value: string;
    if (action === "example") value = webExample(base());
    else if (action === "address") value = `${base()}/mcp`;
    else {
      const token = await invoke<string>("mcp_token");
      value = action === "token" ? token : JSON.stringify({ mcpServers: {
        "wechat-ai-refinery": { type: "http", url: `${base()}/mcp`, headers: { Authorization: `Bearer ${token}` } },
      } }, null, 2);
    }
    if (!await copy(value)) throw new Error("复制失败，请检查剪贴板权限");
    toast(action === "config" ? "已复制配置，内含访问令牌" : action === "example" ? "已复制网页示例，不含令牌" : "已复制");
  }

  async function share(publish: boolean) {
    const text = publish ? el("result").textContent : null;
    if (publish && (!text?.trim() || !await confirm(
      "所有持有令牌的应用和获准网页都可读取这份提炼结果，原有共享将被替换。可到设置中撤回。",
      { title: "共享当前提炼结果", kind: "warning" },
    ))) return;
    if (publish && text !== el("result").textContent) throw new Error("提炼结果已变更，请重新确认");
    render(await invoke<Status>("mcp_share", { text }), false);
    toast(publish ? "结果已共享，可在设置中撤回" : "已撤回共享");
  }

  for (const field of [port, origins]) field.addEventListener("input", controls);
  for (const action of ["toggle", "save", "rotate"] as const) {
    button(action).addEventListener("click", () => void run(() => apply(action)));
  }
  for (const action of ["address", "token", "config", "example"]) {
    button(action).addEventListener("click", () => void run(() => copyFor(action)));
  }
  button("share").addEventListener("click", () => void run(() => share(true)));
  button("revoke").addEventListener("click", () => void run(() => share(false)));
  const refresh = () => run(async () => render(await invoke<Status>("mcp_status"), !changed()));
  document.querySelector('[data-tab="settings"]')?.addEventListener("click", () => void refresh());
  void refresh();
}
