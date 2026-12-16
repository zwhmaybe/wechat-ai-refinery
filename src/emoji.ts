// 微信内置表情资源映射（vite 自动收集 src/assets/emoji 下的 png/gif）
// 来源：微信 4.2.1.52 Weixin.dll 内置名表（105 个标准表情）
//   + 官方 CDN https://res.wx.qq.com/mpres/htmledition/images/icon/emotion/{n}.gif
//   + 100x100 高清 PNG 覆盖同名（视觉更接近 PC 端）
const files = import.meta.glob("./assets/emoji/*.{png,gif}", {
  eager: true,
  query: "?url",
  import: "default",
}) as Record<string, string>;

/** 表情名（不带方括号）→ 资源 URL */
const EMOJI_URL: Record<string, string> = {};
for (const [path, url] of Object.entries(files)) {
  const name = path.replace(/^.*\//, "").replace(/\.(png|gif)$/i, "");
  // PNG 优先（同名时 gif 会被跳过）
  if (!EMOJI_URL[name] || /\.png$/i.test(path)) EMOJI_URL[name] = url;
}

/** 旧名/别名 → 标准名（微信历史版本用过不同叫法） */
const ALIAS: Record<string, string> = {
  冷汗: "汗",
  流汗: "汗",
  奋斗: "加油",
  大笑: "憨笑",
  可爱: "愉快",
  抠鼻: "抠鼻",
  骷髅头: "骷髅",
  枯萎: "凋谢",
  甲虫: "瓢虫",
  羞辱: "糗大了",
  累: "叹",
};

export function emojiUrl(name: string): string | undefined {
  return EMOJI_URL[name] || EMOJI_URL[ALIAS[name] ?? ""];
}

export function hasEmoji(name: string): boolean {
  return !!emojiUrl(name);
}

/** 全部已加载的表情名（供调试/补全参考） */
export function emojiNames(): string[] {
  return Object.keys(EMOJI_URL).sort();
}

const EMOJI_RE = /\[([^\[\]\s]{1,6})\]/g;

/**
 * 把文本节点里的 [微笑] 形式替换成 <img class="wx-emoji">。
 * 只处理能匹配到资源的，其余保持原文（避免误伤「[图片]」这类占位）。
 */
export function appendTextWithEmoji(container: HTMLElement, text: string) {
  let last = 0;
  EMOJI_RE.lastIndex = 0;
  let m: RegExpExecArray | null;
  while ((m = EMOJI_RE.exec(text)) !== null) {
    const url = emojiUrl(m[1]);
    if (!url) continue;
    if (m.index > last) container.appendChild(document.createTextNode(text.slice(last, m.index)));
    const img = document.createElement("img");
    img.className = "wx-emoji";
    img.src = url;
    img.alt = m[0];
    img.title = m[0];
    img.draggable = false;
    container.appendChild(img);
    last = m.index + m[0].length;
  }
  if (last < text.length) container.appendChild(document.createTextNode(text.slice(last)));
}
