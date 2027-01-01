// The body of a message being written, once it holds more than text
// (fork addition — see pcg/寫信格式設計.md).
//
// A body is a run of parts: stretches of text, as typed or with a look of
// their own (bold, red, a link…), and the images and tables between them.
// The same parts are read three ways:
//   - as plain text (`draft.body`) — an image leaves no character behind, a
//     table is a line per row with a tab between cells;
//   - as HTML (`draft.bodyHtml`) — escaped text, `<br>` for a line break,
//     `<img src="cid:…">` for an image, the cleaned `<table>`, `<b>` and the
//     like for a look; `null` when there is nothing but text as typed, which
//     is what keeps a plain draft stored and sent exactly as it always was;
//   - as the nodes the editor shows.
// The HTML never carries image data, only the content id of an image staged
// on the draft: it is saved on every keystroke.
import { fmtWithin, sameFmt, storedTable, styledHtml, UNSTYLED, type Fmt } from "./tableClean";

/** A table pasted into the body: its cleaned HTML (see lib/tableClean.ts) and
 *  the same rows as plain text. It is one thing — put in, taken out and
 *  moved whole, never edited in place. */
export interface TablePart {
  table: string;
  text: string;
}

/** A stretch of text that looks like more than text. */
export interface StyledPart {
  run: string;
  fmt: Fmt;
}

/** A stretch of text, an image named by its content id, or a table. */
export type BodyPart = string | StyledPart | { cid: string } | TablePart;
type TextPart = string | StyledPart;

const isImage = (part: BodyPart): part is { cid: string } => typeof part !== "string" && "cid" in part;
/** Words, whatever they look like: not an image, not a table. */
export const isText = (part: BodyPart): part is TextPart => typeof part === "string" || "run" in part;
const textOf = (part: TextPart) => (typeof part === "string" ? part : part.run);
const fmtOf = (part: TextPart) => (typeof part === "string" ? UNSTYLED : part.fmt);
/** The same text, or some other, looking as `like` does. */
const inLook = (text: string, like: TextPart): TextPart =>
  typeof like === "string" ? text : { run: text, fmt: like.fmt };

/** Add text to the end of a body, to the stretch before it if the two look
 *  alike. A line end has no look; of other blank space only what shows of one
 *  is kept: a line under it, or a fill. */
function addText(parts: BodyPart[], text: string, fmt: Fmt) {
  if (!text) return;
  if (text.length > 1 && text.includes("\n") && !sameFmt(fmt, UNSTYLED)) {
    for (const piece of text.split(/(\n+)/)) addText(parts, piece, /\n/.test(piece) ? UNSTYLED : fmt);
    return;
  }
  const last = parts.at(-1);
  const look = /\S/.test(text) || fmt.underline || fmt.strike || fmt.back ? fmt : UNSTYLED;
  if (last !== undefined && isText(last) && sameFmt(fmtOf(last), look)) {
    parts[parts.length - 1] = inLook(textOf(last) + text, last);
  } else {
    parts.push(sameFmt(look, UNSTYLED) ? text : { run: text, fmt: look });
  }
}
export const isTable = (part: BodyPart): part is TablePart => typeof part !== "string" && "table" in part;

/** Where the composer loads a draft's image from while it is being written
 *  (the `skim-cid` protocol, see `lib.rs`). Stored HTML never holds this
 *  address — it says `cid:` — so it only ever appears in the editor. */
export function draftImageUrl(draftId: number, cid: string): string {
  return `http://skim-cid.localhost/draft/${draftId}/${encodeURIComponent(cid)}`;
}

function escapeHtml(text: string): string {
  return text.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;");
}

/** The plain-text version: the text, with nothing where an image is and a
 *  table's rows where a table is. A table stands on lines of its own, as it
 *  does on screen: the text before it ends its line there, and whatever
 *  comes after starts a new one. */
export function partsToText(parts: BodyPart[]): string {
  let out = "";
  let afterTable = false;
  for (const part of parts) {
    if (isImage(part)) continue;
    if (isTable(part)) {
      if (out && !out.endsWith("\n")) out += "\n";
      out += part.text;
      afterTable = true;
    } else {
      if (afterTable) out += "\n";
      out += textOf(part);
      afterTable = false;
    }
  }
  return out;
}

/** The HTML version, or `null` when text alone says it all. */
export function partsToHtml(parts: BodyPart[]): string | null {
  if (parts.every((p) => typeof p === "string")) return null;
  return parts
    .map((p) =>
      isImage(p)
        ? `<img src="cid:${escapeHtml(p.cid).replace(/"/g, "&quot;")}" alt="">`
        : isTable(p)
          ? p.table
          : typeof p === "string"
            ? escapeHtml(p).replace(/\n/g, "<br>")
            : styledHtml(p.run, p.fmt),
    )
    .join("");
}

// The tables the editor is showing, by the key each carries in `data-table`.
// What is saved for a table is what was handed over here, not what the
// browser's editing may have made of the nodes since.
const shown = new Map<string, TablePart>();
const keys = new Map<string, string>();
// Keys are not guessable: a table that comes back off the clipboard with one
// of them was copied out of this very editor.
const session = Math.random().toString(36).slice(2, 10);

/** Note a table the editor is about to show; returns the key to put on its
 *  element. The same table gets the same key every time. */
export function registerTable(part: TablePart): string {
  let key = keys.get(part.table);
  if (!key) {
    key = `t${keys.size + 1}-${session}`;
    keys.set(part.table, key);
    shown.set(key, part);
  }
  return key;
}

/** The table an element in the editor stands for, if it is one of ours. */
export function shownTable(el: Element): TablePart | null {
  return shown.get(el.getAttribute("data-table") ?? "") ?? null;
}

// Elements that start and end on a line of their own.
const BLOCKS = new Set(["DIV", "P", "LI", "UL", "OL", "BLOCKQUOTE", "PRE", "TABLE", "TR", "H1", "H2", "H3", "H4", "H5", "H6"]);
// Elements whose content is not text to show.
const UNSEEN = new Set(["SCRIPT", "STYLE", "HEAD", "TITLE", "TEMPLATE"]);

/** Read the parts out of a tree of nodes — the editor's own, or stored HTML
 *  once parsed. Only these are taken from it: text and its look (see `Fmt`),
 *  line breaks, the images `cidOf` recognizes, and tables — in the editor the
 *  ones it was given to show, in stored HTML whatever passes the cleaner; no
 *  other markup survives the reading.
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
  const lineStart = () => {
    const last = parts.at(-1);
    return last === undefined || (isText(last) && textOf(last).endsWith("\n"));
  };
  const walk = (node: Node, fmt: Fmt) => {
    for (const child of Array.from(node.childNodes)) {
      if (child.nodeType === Node.TEXT_NODE) {
        // Line ends are "\n" here, as in a textarea, whatever was pasted.
        addText(parts, (child.nodeValue ?? "").replace(/\r\n?/g, "\n"), fmt);
        continue;
      }
      if (child.nodeType !== Node.ELEMENT_NODE) continue;
      const el = child as HTMLElement;
      const tag = el.tagName;
      if (tag === "BR") {
        addText(parts, "\n", fmt);
      } else if (tag === "IMG") {
        const cid = cidOf(el as HTMLImageElement);
        if (cid) parts.push({ cid });
      } else if (tag === "TABLE" && tableOf(el as HTMLTableElement, live)) {
        parts.push(tableOf(el as HTMLTableElement, live) as TablePart);
      } else if (!UNSEEN.has(tag)) {
        const block = BLOCKS.has(tag);
        if (block && !lineStart()) addText(parts, "\n", fmt);
        walk(el, fmtWithin(el, fmt));
        if (block && !lineStart()) addText(parts, "\n", fmt);
      }
    }
  };
  walk(root, UNSTYLED);
  const last = parts.at(-1);
  if (live && last !== undefined && isText(last) && textOf(last).endsWith("\n")) {
    parts.pop();
    if (textOf(last).length > 1) parts.push(inLook(textOf(last).slice(0, -1), last));
  }
  return parts;
}

/** The table an element stands for: one the editor is showing, or — in
 *  stored HTML, or should the editor hold a table it was not given — what the
 *  cleaner makes of it. `null` for a table not worth keeping as one, whose
 *  words are then read as text. */
function tableOf(el: HTMLTableElement, live: boolean): TablePart | null {
  return (live ? shownTable(el) : null) ?? storedTable(el);
}

/** The parts of a stored HTML body. Parsed in a document of its own: nothing
 *  in it runs or loads, and it is never put on the page as markup. A table
 *  in it is read through the cleaner again, not taken on trust. */
export function htmlToParts(html: string): BodyPart[] {
  // With `<body>` said, the spaces the text starts with are part of it.
  const doc = new DOMParser().parseFromString(`<body>${html}`, "text/html");
  return readParts(doc.body, (img) => {
    const src = img.getAttribute("src") ?? "";
    return src.startsWith("cid:") ? src.slice(4) : null;
  });
}

/** The images and tables of a stored HTML body, in order. */
export function objectsIn(html: string | null | undefined): BodyPart[] {
  if (!html) return [];
  return htmlToParts(html).filter((p) => !isText(p));
}

/** Whether an image is the picture under the user's signature rather than one
 *  put into this message. The backend names it so (`SIGNATURE_IMAGE_ID` in
 *  commands/compose.rs). */
export function isSignatureImage(part: BodyPart): boolean {
  return isImage(part) && part.cid.startsWith("sig-");
}

/** The body cut in two where its words (see `wordsOf`) are `at` characters
 *  in. Images and tables standing right at the cut stay with what is above. */
export function cutAt(parts: BodyPart[], at: number): [BodyPart[], BodyPart[]] {
  const above: BodyPart[] = [];
  const below: BodyPart[] = [];
  let left = at;
  for (const part of parts) {
    if (below.length > 0) below.push(part);
    else if (!isText(part)) above.push(part);
    else if (textOf(part).length <= left) {
      above.push(part);
      left -= textOf(part).length;
    } else {
      if (left > 0) above.push(inLook(textOf(part).slice(0, left), part));
      below.push(inLook(textOf(part).slice(left), part));
      left = 0;
    }
  }
  return [above, below];
}

/** The body with `object` put in where its plain-text version (see
 *  `partsToText`) is `at` characters in; at the very end if that is past it,
 *  or inside a table's rows. */
export function insertAt(parts: BodyPart[], at: number, object: BodyPart): BodyPart[] {
  for (const [i, part] of parts.entries()) {
    if (!isText(part)) continue;
    const text = textOf(part);
    const end = partsToText(parts.slice(0, i + 1)).length;
    const from = at - (end - text.length);
    if (from < 0 || at > end) continue;
    return [
      ...parts.slice(0, i),
      ...(from > 0 ? [inLook(text.slice(0, from), part)] : []),
      object,
      ...(from < text.length ? [inLook(text.slice(from), part)] : []),
      ...parts.slice(i + 1),
    ];
  }
  return [...parts, object];
}

/** The words of a body: its text without the rows of its tables. */
export function wordsOf(parts: BodyPart[]): string {
  return parts.filter(isText).map(textOf).join("");
}

/** A body rebuilt around its images and tables: `above`, then they, then
 *  `below`. This is how text written from outside the editor (the AI
 *  co-author) meets a body that has them in it — the words are replaced, the
 *  images and tables are kept, in order, under the new words and over
 *  whatever must stay last. */
export function around(above: string, objects: BodyPart[], below: string | BodyPart[]): BodyPart[] {
  const parts: BodyPart[] = [];
  if (above) parts.push(above);
  for (const object of objects) if (!isText(object)) parts.push(object);
  if (typeof below !== "string") parts.push(...below);
  else if (below) parts.push(below);
  return parts;
}

/** `around`, for images alone. */
export function aroundImages(above: string, cids: string[], below: string): BodyPart[] {
  return around(
    above,
    cids.map((cid) => ({ cid })),
    below,
  );
}

/** The same body with its text changed to `text`, each image and table
 *  staying where it was among the characters that did not change (found from
 *  both ends). One inside the stretch that did change ends up right after it.
 *  The text that did not change keeps its look.
 *
 *  `text` is the whole plain-text version, so it has the rows of every table
 *  in it: those are taken back out, the table itself standing for them. */
export function retext(styled: BodyPart[], text: string): BodyPart[] {
  const parts: BodyPart[] = [];
  for (const part of styled) {
    if (isText(part)) addText(parts, textOf(part), UNSTYLED);
    else parts.push(part);
  }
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
  let written = 0; // characters of the new text written so far
  // A table that had nothing after it had no line end after it either: if
  // text follows it now, that text's first line end is the one that sets
  // the two apart, which the table stands for as well.
  let open = false;
  const write = (upTo: number) => {
    let from = written;
    written = Math.max(written, upTo);
    if (open && from < upTo && text[from] === "\n") {
      from++;
      open = false;
    }
    if (from < upTo) {
      out.push(text.slice(from, upTo));
      open = false;
    }
  };
  const shift = text.length - old.length;
  // Where a stretch of the old text is in the new one: untouched before
  // the part that changed, shifted after it, and inside it nowhere.
  const place = (from: number, to: number) =>
    to <= head ? from : from >= old.length - tail ? from + shift : null;
  parts.forEach((part, i) => {
    if (typeof part === "string") return;
    // An image sits at a point of the old text. A table covers its rows
    // there, with the line ends that set it apart from the text around it.
    const start = partsToText(parts.slice(0, i)).length;
    if (!isTable(part)) {
      write(place(start, start) ?? text.length - tail);
      out.push(part);
      return;
    }
    const rowsEnd = partsToText(parts.slice(0, i + 1)).length;
    const rows = rowsEnd - part.text.length;
    const closed = typeof parts.slice(i + 1).find((p) => !isImage(p)) === "string";
    // With both line ends if they are still there, with one, or bare: the
    // text beside a table may have gone, line end and all.
    const spans: [number, number][] = [
      [start, rowsEnd + (closed ? 1 : 0)],
      [rows, rowsEnd + (closed ? 1 : 0)],
      [start, rowsEnd],
      [rows, rowsEnd],
    ];
    const span = spans.find(([from, to]) => place(from, to) !== null);
    if (span) {
      const at = place(span[0], span[1]) as number;
      write(at);
      written = Math.max(written, at + span[1] - span[0]);
      open = span[1] === rowsEnd;
    } else {
      // Its rows are somewhere in the text that changed: the table goes
      // after that, and the rows stay behind as text.
      write(text.length - tail);
      open = false;
    }
    out.push(part);
  });
  write(text.length);

  // Where each stretch with a look of its own is in the new text: what is
  // left of it before the part that changed, and after.
  const looks: [from: number, to: number, fmt: Fmt][] = [];
  styled.forEach((part, i) => {
    if (!isText(part) || typeof part === "string") return;
    const to = partsToText(styled.slice(0, i + 1)).length;
    const from = to - part.run.length;
    looks.push([from, Math.min(to, head), part.fmt]);
    looks.push([Math.max(from, old.length - tail) + shift, to + shift, part.fmt]);
  });
  if (looks.length === 0) return out;
  const dressed: BodyPart[] = [];
  out.forEach((part, i) => {
    if (!isText(part)) {
      dressed.push(part);
      return;
    }
    const words = textOf(part);
    const end = partsToText(out.slice(0, i + 1)).length;
    const start = end - words.length;
    let at = start;
    for (const [from, to, fmt] of looks) {
      const a = Math.max(from, at);
      const b = Math.min(to, end);
      if (a >= b) continue;
      addText(dressed, words.slice(at - start, a - start), UNSTYLED);
      addText(dressed, words.slice(a - start, b - start), fmt);
      at = b;
    }
    addText(dressed, words.slice(at - start), UNSTYLED);
  });
  return dressed;
}
