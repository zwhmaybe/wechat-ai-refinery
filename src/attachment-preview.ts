import { convertFileSrc, invoke } from "@tauri-apps/api/core";

export interface ContextItem {
  key: string;
  kind: string;
  label: string;
  detail: string;
  canParse: boolean;
  localId?: number | null;
  md5?: string | null;
  mediaLength?: number | null;
  fileTs?: number | null;
}

type FileRef = { dbStorage: string; fileName: string; mediaLength?: number | null; fileTs?: number | null };
type View = "video" | "audio" | "img" | "html" | "text" | "excerpt";
function inlineView(name: string): View | null {
  if (/\.html?$/i.test(name)) return "html";
  if (/\.(mp4|m4v|mov|webm)$/i.test(name)) return "video";
  if (/\.(mp3|m4a|wav|ogg|flac|aac)$/i.test(name)) return "audio";
  if (/\.(jpg|jpeg|png|gif|webp|bmp|avif)$/i.test(name)) return "img";
  if (/\.(txt|log|md|xml|json|ini|yaml|yml|toml|sql|py|js|ts|css|rs|go|java|c|cpp|h|bat|sh)$/i.test(name)) return "text";
  return null;
}

const modal = document.getElementById("file-preview-modal")!;
const body = document.getElementById("fp-body")!;
const close = document.getElementById("fp-close")!;
const picker = document.getElementById("ctx-picker")!;
const status = document.getElementById("fp-status")!;
const open = document.getElementById("fp-open") as HTMLButtonElement;
const reveal = document.getElementById("fp-reveal") as HTMLButtonElement;
const expand = document.getElementById("fp-expand")!;
let ticket = 0;
let trigger: HTMLElement | null = null;

function maximize(value: boolean) {
  modal.classList.toggle("fp-max", value);
  expand.setAttribute("aria-pressed", String(value));
  expand.textContent = value ? "还原" : "最大化";
}
expand.onclick = () => maximize(!modal.classList.contains("fp-max"));

export function closeAttachmentPreview() {
  if (modal.classList.contains("hidden")) return;
  ticket++;
  const player = body.querySelector<HTMLMediaElement>("video, audio");
  if (player) {
    player.onerror = null;
    player.pause();
    player.removeAttribute("src");
    player.load();
  }
  body.replaceChildren();
  modal.classList.add("hidden");
  modal.classList.remove("fp-page");
  maximize(false);
  open.onclick = reveal.onclick = null;
  picker.inert = false;
  trigger?.focus({ preventScroll: true });
  trigger = null;
}
close.addEventListener("click", closeAttachmentPreview);
modal.addEventListener("click", (e) => {
  if (e.target === modal) closeAttachmentPreview();
});
document.addEventListener("keydown", (e) => {
  if (e.key === "Escape" && !document.fullscreenElement) closeAttachmentPreview();
});

// 只有明确选择「提炼摘录」才渲染截取后的正文。
function renderExcerpt(text: string) {
  body.replaceChildren();
  const sections = text.split(/^===== (.+?) =====\r?$/m);
  for (let i = 0; i < sections.length; i += 2) {
    const title = sections[i - 1] || "";
    const sheet = title.startsWith("工作表：");
    if (title) {
      const heading = document.createElement(sheet || /^第 \d+ 页$/.test(title) ? "h4" : "h3");
      heading.textContent = title;
      body.append(heading);
    }
    const content = sections[i].replace(/^\r?\n|[\r\n]+$/g, "");
    if (!content) continue;
    if (!sheet) {
      const pre = document.createElement("pre");
      pre.textContent = content;
      body.append(pre);
      continue;
    }
    const scroll = document.createElement("div");
    scroll.className = "fp-sheet";
    const table = document.createElement("table");
    table.setAttribute("aria-label", title);
    for (const line of content.split(/\r?\n/)) {
      if (!line) continue;
      const row = table.insertRow();
      for (const value of line.split("\t")) row.insertCell().textContent = value;
    }
    scroll.append(table);
    body.append(scroll);
  }
  if (!body.childElementCount) body.textContent = "（空文件）";
}

function actionsFor(file: FileRef) {
  return (locate: boolean) => invoke<void>("attachment_action", { ...file, reveal: locate });
}

function begin(button: HTMLElement, label: string) {
  closeAttachmentPreview();
  trigger = button;
  document.getElementById("fp-title")!.textContent = label;
  status.textContent = "";
  body.textContent = "正在读取本地附件…";
  modal.classList.remove("hidden");
  picker.inert = true;
  open.hidden = reveal.hidden = true;
  close.focus();
  body.scrollTop = 0;
  return ++ticket;
}

function bindToolbar(current: number, action: (locate: boolean) => Promise<void>, canOpen = true) {
  open.hidden = !canOpen;
  reveal.hidden = false;
  for (const btn of [open, reveal]) {
    btn.onclick = () => void action(btn === reveal).catch((e) => {
      if (current === ticket) status.textContent = String(e);
    });
  }
}

async function showPreview(button: HTMLElement, label: string, kind: View, file?: FileRef, videoArgs?: Record<string, unknown>) {
  const current = begin(button, kind === "excerpt" ? `${label} · 提炼摘录` : label);
  if (file) bindToolbar(current, actionsFor(file), opensNatively(label));
  try {
    if (kind === "excerpt") {
      const text = await invoke<string>("preview_file_content", file);
      if (current === ticket) {
        status.textContent = "仅显示提炼用的文字，最多 6000 字";
        renderExcerpt(text);
      }
      return;
    }
    if (kind === "html" || kind === "text") {
      const original = await invoke<{ value: string; incomplete: boolean }>("read_attachment", file);
      if (current !== ticket) return;
      if (kind === "html") {
        const frame = document.createElement("iframe");
        frame.title = label;
        frame.setAttribute("sandbox", "allow-scripts");
        frame.referrerPolicy = "no-referrer";
        frame.srcdoc = original.value;
        if (original.incomplete) status.textContent = "部分资源未载入，可用浏览器打开原件";
        modal.classList.add("fp-page");
        body.replaceChildren(frame);
      } else {
        const pre = document.createElement("pre");
        pre.className = "fp-source";
        pre.textContent = original.value || "（空文件）";
        body.replaceChildren(pre);
      }
      return;
    }
    const path = videoArgs ? await invoke<string>("get_video_asset", videoArgs)
      : await invoke<string>("get_attachment_asset", file);
    if (current !== ticket) return;
    if (!file) bindToolbar(current, (locate) => invoke(locate ? "reveal_file" : "open_file", { path }));
    const media = document.createElement(kind);
    if (media instanceof HTMLMediaElement) {
      media.controls = true;
      media.autoplay = true;
      if (media instanceof HTMLVideoElement) media.playsInline = true;
    } else {
      media.alt = label;
    }
    media.onerror = () => {
      if (current === ticket) body.textContent = "本地文件加载失败，请点「打开原件」用系统程序查看。";
    };
    body.replaceChildren(media);
    media.src = convertFileSrc(path);
  } catch (e) {
    if (current !== ticket) return;
    body.textContent = String(e) === "NO_ORIGINAL"
      ? "本地没有原视频，请先在微信中下载视频，再点击播放。"
      : String(e);
  }
}

function opensNatively(name: string) {
  return /\.(html?|pdf|doc[xm]?|rtf|wps|xls[xmb]?|et|ppt[xm]?|ppsx?|dps|od[tsp]|zip|rar|7z|tar|gz|txt|md|log|csv|tsv|json|xml|ya?ml|svg|tiff?|heic|mkv|avi|wmv|amr|silk|mp4|m4v|mov|webm|mp3|m4a|wav|ogg|flac|aac|jpe?g|png|gif|webp|bmp|avif)$/i.test(name);
}

function actionButton(text: string, label: string, action: (button: HTMLButtonElement) => void) {
  const btn = document.createElement("button");
  btn.type = "button";
  btn.className = "ctx-open";
  btn.textContent = text;
  btn.title = `${text} ${label}`;
  btn.setAttribute("aria-label", btn.title);
  btn.onclick = (e) => {
    e.preventDefault();
    e.stopPropagation();
    action(btn);
  };
  return btn;
}

export function addFileActions(row: HTMLElement, file: FileRef, canParse: boolean) {
  const label = file.fileName;
  const view = inlineView(label);
  const native = opensNatively(label);
  const run = actionsFor(file);
  const local = (locate: boolean) => actionButton(locate ? "定位" : "打开原件", label, async (btn) => {
    btn.disabled = true;
    try { await run(locate); }
    catch (e) {
      if (!btn.isConnected || btn.closest(".hidden")) return;
      const current = begin(btn, label);
      bindToolbar(current, run, native);
      body.textContent = String(e);
    } finally { btn.disabled = false; }
  });
  if (view) {
    const text = view === "video" || view === "audio" ? "播放" : "预览";
    const btn = actionButton(text, label, (b) => void showPreview(b, label, view, file));
    btn.className = "ctx-preview";
    row.append(btn);
  }
  if (native) row.append(local(false));
  if (canParse) {
    row.append(actionButton("提炼摘录", label, (b) => void showPreview(b, label, "excerpt", file)));
  }
  if (!view || !canParse) row.append(local(true));
}

export function addAttachmentPreview(row: HTMLElement, item: ContextItem, source: {
  dbStorage: string; decDir: string; sessionId: string;
}) {
  if (item.kind === "文件") {
    row.querySelector(".ctx-detail")!.textContent = item.canParse ? "" : "仅提炼文件名";
    addFileActions(row, { dbStorage: source.dbStorage, fileName: item.label, mediaLength: item.mediaLength, fileTs: item.fileTs }, item.canParse);
    return;
  }
  if (item.kind !== "视频") return;
  const args = { ...source, localId: item.localId, md5: item.md5 ?? null };
  const play = (b: HTMLButtonElement) => void showPreview(b, item.label, "video", undefined, { ...args, mediaLength: item.mediaLength ?? null });
  const cover = actionButton("播放", item.label, play);
  cover.textContent = "";
  cover.className = "ctx-thumb ctx-video";
  cover.setAttribute("aria-label", `播放视频封面 ${item.label}`);
  row.insertBefore(cover, row.querySelector(".ctx-label"));
  if (item.localId != null) {
    void invoke<string>("get_video_thumb", args).then((b64) => {
      const img = new Image();
      img.alt = "";
      img.src = `data:image/jpeg;base64,${b64}`;
      img.onerror = () => img.remove();
      cover.append(img);
    }).catch(() => { /* 没有封面也可以播放本地原视频 */ });
  }
  row.querySelector(".ctx-detail")!.textContent = item.detail.match(/\d+秒/)?.[0] || "";
  const btn = actionButton("播放", item.label, play);
  btn.className = "ctx-preview";
  row.append(btn);
}
