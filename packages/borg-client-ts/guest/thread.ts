import type { BlockEntry } from "../src/types.ts";

// A deliberately small text-only Markdown subset. No HTML, images or live links.
function format(body: HTMLElement, text: string) {
  const parts = text.split(/^```[\w.+-]*[ \t]*\r?$/m);
  for (const [index, part] of parts.entries()) {
    if (!part.trim()) continue;
    if (index % 2) {
      const pre = document.createElement("pre");
      pre.textContent = part.replace(/^\n|\n$/g, "");
      body.append(pre);
      continue;
    }
    const prose = part.trim().replace(/^[-*] /gm, "• ");
    let at = 0;
    for (const m of prose.matchAll(/`([^`\n]+)`|\*\*([^*\n]+)\*\*|^#{1,6} (.+)$/gm)) {
      const inline = document.createElement(m[1] ? "code" : "strong");
      inline.textContent = (m[1] ?? m[2] ?? m[3])!;
      body.append(prose.slice(at, m.index), inline);
      at = m.index + m[0].length;
    }
    body.append(prose.slice(at));
  }
}

function message({ block, committed }: BlockEntry) {
  const assistant = block.kind === "markdown";
  if (!assistant && !(block.kind === "systemNotice" && block.code === "user_prompt")) return;
  if (!block.text.trim()) return; // Filtered entries still advance the wire sequence.
  const guest = !assistant && /^\[Guest: ([A-Za-z0-9 ._'-]{1,48})\] /.exec(block.text);
  const article = document.createElement("article");
  article.className = assistant ? "borg" : guest ? "guest" : "host";
  const sender = document.createElement("h2");
  sender.textContent = assistant ? "Borg" : guest ? guest[1]! : "Host";
  const avatar = document.createElement("span");
  avatar.className = "avatar";
  avatar.ariaHidden = "true";
  if (assistant) avatar.append(document.querySelector("header .logo")!.cloneNode(true));
  else avatar.textContent = sender.textContent[0]!.toUpperCase();
  if (guest) {
    const badge = document.createElement("span");
    badge.textContent = "Guest";
    sender.append(badge);
  }
  const body = document.createElement("div");
  body.dir = "auto";
  if (assistant && committed) format(body, block.text);
  else body.textContent = guest ? block.text.slice(guest[0].length) : block.text;
  article.append(avatar, sender, body);
  return article;
}

// The SDK shares unchanged entries. Reconcile only the new/replaced blocks, not
// the whole transcript, so reading, selections and code scroll positions survive.
export function thread(container: HTMLElement) {
  let previous: readonly BlockEntry[] | undefined;
  const rows = new Map<bigint, { entry: BlockEntry; node: HTMLElement }>();
  return (blocks: readonly BlockEntry[]) => {
    if (previous === blocks) return;
    previous = blocks;
    const stale = new Set(rows.keys());
    let next = container.firstElementChild;
    for (const entry of blocks) {
      const id = entry.blockId;
      let row = rows.get(id);
      if (row && row.entry !== entry && !entry.committed && !row.entry.committed && entry.block.kind === "markdown" &&
          row.entry.block.kind === "markdown" && entry.block.text.startsWith(row.entry.block.text)) {
        const text = row.node.lastElementChild!.firstChild as Text;
        text.appendData(entry.block.text.slice(row.entry.block.text.length));
        row.entry = entry;
      } else if (row?.entry !== entry) {
        const node = message(entry);
        if (!node) continue;
        if (row) {
          if (next === row.node) next = node;
          row.node.replaceWith(node);
        }
        row = { entry, node };
        rows.set(id, row);
      }
      if (next !== row.node) container.insertBefore(row.node, next);
      next = row.node.nextElementSibling;
      stale.delete(id);
    }
    for (const id of stale) {
      rows.get(id)!.node.remove();
      rows.delete(id);
    }
  };
}
