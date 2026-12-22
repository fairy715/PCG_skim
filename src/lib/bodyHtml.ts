// The body of a message being written, once it holds more than text
// (fork addition — see pcg/寫信格式設計.md).
//
// A body is a run of parts: stretches of text and the images between them.
// The same parts are read three ways:
//   - as plain text (`draft.body`) — images leave no character behind;
//   - as HTML (`draft.bodyHtml`) — escaped text, `<br>` for a line break and
//     `<img src="cid:…">` for an image; `null` when there is no image, which
//     is what keeps a plain draft stored and sent exactly as it always was;
//   - as the nodes the editor shows.
// The HTML never carries image data, only the content id of an image staged
// on the draft: it is saved on every keystroke.

/** A stretch of text, or an image named by its content id. */
export type BodyPart = string | { cid: string };

const isImage = (part: BodyPart): part is { cid: string } => typeof part !== "string";

/** Where the composer loads a draft's image from while it is being written
 *  (the `skim-cid` protocol, see `lib.rs`). Stored HTML never holds this
 *  address — it says `cid:` — so it only ever appears in the editor. */
export function draftImageUrl(draftId: number, cid: string): string {
  return `http://skim-cid.localhost/draft/${draftId}/${encodeURIComponent(cid)}`;
}

function escapeHtml(text: string): string {
  return text.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;");
}

/** The plain-text version: the text, with nothing where an image is. */
export function partsToText(parts: BodyPart[]): string {
  return parts.filter((p) => !isImage(p)).join("");
}

/** The HTML version, or `null` when text alone says it all. */
export function partsToHtml(parts: BodyPart[]): string | null {
  if (!parts.some(isImage)) return null;
  return parts
    .map((p) =>
      isImage(p)
        ? `<img src="cid:${escapeHtml(p.cid).replace(/"/g, "&quot;")}" alt="">`
        : escapeHtml(p).replace(/\n/g, "<br>"),
    )
    .join("");
}

// Elements that start and end on a line of their own.
const BLOCKS = new Set(["DIV", "P", "LI", "UL", "OL", "BLOCKQUOTE", "PRE", "TABLE", "TR", "H1", "H2", "H3", "H4", "H5", "H6"]);
// Elements whose content is not text to show.
const UNSEEN = new Set(["SCRIPT", "STYLE", "HEAD", "TITLE", "TEMPLATE"]);

/** Read the parts out of a tree of nodes — the editor's own, or stored HTML
 *  once parsed. Only three things are taken from it: text, line breaks, and
 *  the images `cidOf` recognizes; no other markup survives the reading.
 *
 *  `live` is for the editor: the browser keeps one extra line break at the
 *  very end of an editable block so that the caret has a line to sit on, and
 *  that one is not the user's. */
export function readParts(
  root: Node,
  cidOf: (img: HTMLImageElement) => string | null,
  live = false,
): BodyPart[] {
  const parts: BodyPart[] = [];
  let text = "";
  const lineStart = () => (text ? text.endsWith("\n") : parts.length === 0);
  const walk = (node: Node) => {
    for (const child of Array.from(node.childNodes)) {
      if (child.nodeType === Node.TEXT_NODE) {
        // Line ends are "\n" here, as in a textarea, whatever was pasted.
        text += (child.nodeValue ?? "").replace(/\r\n?/g, "\n");
        continue;
      }
      if (child.nodeType !== Node.ELEMENT_NODE) continue;
      const el = child as HTMLElement;
      const tag = el.tagName;
      if (tag === "BR") {
        text += "\n";
      } else if (tag === "IMG") {
        const cid = cidOf(el as HTMLImageElement);
        if (cid) {
          if (text) parts.push(text);
          text = "";
          parts.push({ cid });
        }
      } else if (!UNSEEN.has(tag)) {
        const block = BLOCKS.has(tag);
        if (block && !lineStart()) text += "\n";
        walk(el);
        if (block && !lineStart()) text += "\n";
      }
    }
  };
  walk(root);
  if (live && text.endsWith("\n")) text = text.slice(0, -1);
  if (text) parts.push(text);
  return parts;
}

/** The parts of a stored HTML body. Parsed in a document of its own: nothing
 *  in it runs or loads, and it is never put on the page as markup. */
export function htmlToParts(html: string): BodyPart[] {
  const doc = new DOMParser().parseFromString(html, "text/html");
  return readParts(doc.body, (img) => {
    const src = img.getAttribute("src") ?? "";
    return src.startsWith("cid:") ? src.slice(4) : null;
  });
}

/** The content ids of the images in a stored HTML body, in order. */
export function imagesIn(html: string | null | undefined): string[] {
  if (!html) return [];
  return htmlToParts(html)
    .filter(isImage)
    .map((p) => p.cid);
}

/** A body rebuilt around its images: `above`, then the images, then `below`.
 *  This is how text written from outside the editor (the AI co-author) meets
 *  a body that has images in it — the words are replaced, the images are
 *  kept, in order, under the new words and over whatever must stay last. */
export function aroundImages(above: string, cids: string[], below: string): BodyPart[] {
  const parts: BodyPart[] = [];
  if (above) parts.push(above);
  for (const cid of cids) parts.push({ cid });
  if (below) parts.push(below);
  return parts;
}

/** The same body with its text changed to `text`, each image staying where it
 *  was among the characters that did not change (found from both ends). An
 *  image inside the stretch that did change ends up right after it. */
export function retext(parts: BodyPart[], text: string): BodyPart[] {
  const old = partsToText(parts);
  let head = 0;
  while (head < old.length && head < text.length && old[head] === text[head]) head++;
  let tail = 0;
  while (
    tail < old.length - head &&
    tail < text.length - head &&
    old[old.length - 1 - tail] === text[text.length - 1 - tail]
  ) {
    tail++;
  }
  const out: BodyPart[] = [];
  let seen = 0; // characters of the old text passed so far
  let written = 0; // characters of the new text written so far
  for (const part of parts) {
    if (!isImage(part)) {
      seen += part.length;
      continue;
    }
    const at =
      seen <= head ? seen : seen >= old.length - tail ? text.length - (old.length - seen) : text.length - tail;
    if (at > written) out.push(text.slice(written, at));
    written = Math.max(written, at);
    out.push(part);
  }
  if (written < text.length) out.push(text.slice(written));
  return out;
}
