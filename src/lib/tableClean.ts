// Tables and formatted text pasted into a message body (fork addition — see
// pcg/寫信格式設計.md, stages 2 and 5).
//
// A table copied from a spreadsheet, a word processor or a web page arrives
// as HTML nobody here wrote. None of that markup is ever put on the page or
// into a draft. It is parsed into a document of its own (`DOMParser`: nothing
// in such a document runs, loads or is shown), read there, and what is kept
// is written out again from nothing: only the elements, attributes and style
// properties named in this file, each value checked. The same reading is
// applied to a draft's stored HTML when it is opened — stored HTML is not
// trusted either — and the Rust side cleans it once more before it is sent.
//
// Kept: gridlines, fills, text colour, bold/italic/underline/strike,
// alignment, merged cells, column widths, line breaks inside a cell and
// http/https/mailto links. Dropped: fonts and sizes (the table follows the
// message's own), row heights, classes, ids, images, everything else.
import type { BodyPart, TablePart } from "./bodyHtml";

/** More cells than this, or more cleaned HTML, and a paste is not kept as a
 *  table: the draft is saved on every edit and sent whole. */
export const MAX_TABLE_CELLS = 2000;
export const MAX_TABLE_BYTES = 300 * 1024;
/** Clipboard HTML beyond this is not even parsed. */
const MAX_PASTE_CHARS = 8_000_000;
const MAX_RULES = 2000;
const MAX_SPAN = 1000;

/** What a cell with no border of its own gets when no cell in its table has
 *  one: a spreadsheet's on-screen gridlines are not borders, and without any
 *  the cells read as words that fail to line up. */
const GRID = "1px solid #cccccc";
/** What `<table border="1">` draws around each of its cells. */
const ATTR_BORDER = "1px solid #808080";
/** Every cell's padding, so that words and numbers do not touch the lines. */
const PADDING = "3px 6px";

type Decl = [property: string, value: string];

/** How a stretch of text looks, in a cell or in the body itself. */
export interface Fmt {
  bold: boolean;
  italic: boolean;
  underline: boolean;
  strike: boolean;
  color: string | null;
  back: string | null;
  href: string | null;
}
interface Run extends Fmt {
  text: string;
}
/** Text as typed, with nothing said about it. */
export const UNSTYLED: Fmt = {
  bold: false,
  italic: false,
  underline: false,
  strike: false,
  color: null,
  back: null,
  href: null,
};
interface Cell {
  head: boolean;
  colspan: number;
  rowspan: number;
  style: Decl[];
  /** What its text looks like where nothing inside says otherwise. */
  base: Fmt;
  lines: Run[][];
}
/** A table as kept: nothing in it but what this file put there. */
interface Table {
  /** Column widths, when any column has one. */
  cols: (string | null)[];
  rows: Cell[][];
}

// ---- What the pasted document says about looks ----

interface Rule {
  selector: string;
  weight: number;
  order: number;
  css: string;
}
interface Env {
  rules: Rule[];
  /** Never attached to anything: its `style` is only a parser for
   *  declarations, in the document that cannot load. */
  probe: HTMLElement;
}

/** The only properties ever read out of a rule or a `style` attribute. */
const RELEVANT =
  /border|background|color|font-weight|font-style|text-decoration|text-align|vertical-align|width|display|white-space/i;

/** Office writes a few border styles CSS does not have; left as they are the
 *  whole declaration is invalid and the line is lost. */
function tidy(css: string): string {
  return css
    .replace(/!\s*important/gi, "")
    .replace(/\bhairline\b/gi, "solid")
    .replace(/\b(dot-dot-dash|dot-dash|dash-dot-slanted|dash-small-gap)\b/gi, "dashed");
}

function weightOf(selector: string): number {
  const ids = selector.match(/#[\w-]+/g)?.length ?? 0;
  const classes = selector.match(/\.[\w-]+|\[[^\]]*\]|:(?!:)[\w-]+/g)?.length ?? 0;
  const bare = selector.replace(/#[\w-]+|\.[\w-]+|\[[^\]]*\]|::?[\w-]+(\([^)]*\))?/g, " ");
  const types = bare.match(/[a-zA-Z][\w-]*/g)?.length ?? 0;
  return ids * 10000 + classes * 100 + types;
}

/** The style rules of a pasted document, weakest first. Excel and Word put a
 *  cell's gridlines and fill here, in class rules, not on the cell. The text
 *  is split into rules by hand — it is never given to the page as a
 *  stylesheet — and `@import`, `@font-face` and every other at-rule is
 *  skipped whole. */
function styleRules(doc: Document, probe: HTMLElement): Rule[] {
  let css = "";
  for (const style of Array.from(doc.querySelectorAll("style"))) css += `${style.textContent ?? ""}\n`;
  if (!css.trim()) return [];
  css = css.replace(/\/\*[\s\S]*?\*\//g, "").replace(/<!--|-->/g, "");
  const rules: Rule[] = [];
  let at = 0;
  while (at < css.length && rules.length < MAX_RULES) {
    const open = css.indexOf("{", at);
    if (open < 0) break;
    const prelude = css.slice(at, open).trim();
    if (prelude.startsWith("@")) {
      const semi = css.indexOf(";", at);
      if (semi >= 0 && semi < open) {
        at = semi + 1; // a statement: @import …;
        continue;
      }
      let depth = 1; // a block, which may hold blocks of its own
      let end = open + 1;
      while (end < css.length && depth > 0) {
        if (css[end] === "{") depth++;
        else if (css[end] === "}") depth--;
        end++;
      }
      at = end;
      continue;
    }
    const close = css.indexOf("}", open);
    if (close < 0) break;
    const body = css.slice(open + 1, close);
    at = close + 1;
    if (!RELEVANT.test(body)) continue;
    for (const one of prelude.split(",")) {
      const selector = one.trim();
      if (!selector) continue;
      try {
        probe.matches(selector); // throws on a selector the browser cannot read
      } catch {
        continue;
      }
      rules.push({ selector, weight: weightOf(selector), order: rules.length, css: tidy(body) });
    }
  }
  return rules.sort((a, b) => a.weight - b.weight || a.order - b.order);
}

const envs = new WeakMap<Document, Env>();
function envOf(doc: Document): Env {
  let env = envs.get(doc);
  if (!env) {
    const probe = doc.createElement("span");
    env = { rules: styleRules(doc, probe), probe };
    envs.set(doc, env);
  }
  return env;
}

// ---- Values ----

const LENGTH = /^(0|(\d+\.?\d*|\.\d+)(px|pt|em|rem|ex|ch|cm|mm|in|pc|%))$/;
const ZERO = /^(0+\.?0*|0*\.0+)[a-z%]*$/;

function lengthOf(value: string): string | null {
  const v = value.trim().toLowerCase();
  return v.length <= 12 && LENGTH.test(v) && !ZERO.test(v) ? v : null;
}

const hex2 = (n: number) => Math.max(0, Math.min(255, Math.round(n))).toString(16).padStart(2, "0");

/** A colour as `#rrggbb` (or a plain colour name), `null` for none. The two
 *  system colours Office uses are written out: on the recipient's screen
 *  "window text" may not be the black it was here. */
function colourOf(value: string): string | null {
  const v = value.trim().toLowerCase();
  if (!v) return null;
  if (v === "windowtext") return "#000000";
  if (v === "window") return "#ffffff";
  if (/^(transparent|inherit|initial|unset|revert|currentcolor|auto|none)$/.test(v)) return null;
  let m = /^#([0-9a-f]{3})$/.exec(v);
  if (m) return `#${m[1].replace(/./g, "$&$&")}`;
  if (/^#[0-9a-f]{6}$/.test(v)) return v;
  m = /^rgba?\(\s*(\d+(?:\.\d+)?)[\s,]+(\d+(?:\.\d+)?)[\s,]+(\d+(?:\.\d+)?)(?:[\s,/]+(\d*\.?\d+)(%?))?\s*\)$/.exec(v);
  if (m) {
    const alpha = m[4] === undefined ? 1 : Math.min(1, Number(m[4]) / (m[5] ? 100 : 1));
    if (alpha <= 0) return null;
    // Mail is read on white: a see-through colour is the colour it makes there.
    const on = (c: string) => Number(c) * alpha + 255 * (1 - alpha);
    return `#${hex2(on(m[1]))}${hex2(on(m[2]))}${hex2(on(m[3]))}`;
  }
  return /^[a-z]{3,24}$/.test(v) ? v : null;
}

/** `bgcolor="FFFF00"` and friends: the old attributes take a colour with or
 *  without its `#`. */
function legacyColour(value: string): string | null {
  const v = value.trim();
  if (/^#?[0-9a-f]{6}$/i.test(v)) return v.startsWith("#") ? v : `#${v}`;
  return /^#[0-9a-f]{3}$/i.test(v) || /^[a-z]{3,24}$/i.test(v) ? v : null;
}

/** Where a link in a cell may point: the web or a mailbox. */
function hrefOf(value: string | null): string | null {
  const v = (value ?? "").trim();
  if (!/^(https?:\/\/|mailto:)/i.test(v)) return null;
  return v.length <= 2000 && !/[\s\u0000-\u001f"<>\\]/.test(v) ? v : null;
}

// ---- How one element looks ----

/** A border side: the declaration, `null` for "none", `undefined` when the
 *  element says nothing about that side. */
type Side = string | null | undefined;

interface Look {
  hidden: boolean;
  sides: [Side, Side, Side, Side];
  back: string | null;
  color: string | null;
  bold: boolean | null;
  italic: boolean | null;
  underline: boolean;
  strike: boolean;
  align: string | null;
  valign: string | null;
  width: string | null;
  /** Its spaces and line ends are shown as they are. */
  pre: boolean | null;
  /** It stands on a line of its own, whatever element it is — or not. */
  block: boolean | null;
  /** What is in it stands apart from one another. */
  flex: boolean;
}

const PLAIN: Look = {
  hidden: false,
  sides: [undefined, undefined, undefined, undefined],
  back: null,
  color: null,
  bold: null,
  italic: null,
  underline: false,
  strike: false,
  align: null,
  valign: null,
  width: null,
  pre: null,
  block: null,
  flex: false,
};

const SIDES = ["top", "right", "bottom", "left"] as const;
const LINES: Record<string, string> = {
  solid: "solid",
  dashed: "dashed",
  dotted: "dotted",
  double: "double",
  groove: "solid",
  ridge: "solid",
  inset: "solid",
  outset: "solid",
};

/** The old presentational attributes, as the declarations they stand for.
 *  Every value is checked before it is written into the text. */
function hints(el: Element): string {
  if (el.attributes.length === 0) return "";
  const tag = el.tagName;
  let css = "";
  const back = el.getAttribute("bgcolor");
  const colour = back ? legacyColour(back) : null;
  if (colour) css += `background-color:${colour};`;
  const align = el.getAttribute("align")?.trim().toLowerCase();
  if (align && tag !== "TABLE" && /^(left|right|center|justify)$/.test(align)) css += `text-align:${align};`;
  const valign = el.getAttribute("valign")?.trim().toLowerCase();
  if (valign && /^(top|middle|bottom|baseline)$/.test(valign)) css += `vertical-align:${valign};`;
  if (tag === "TD" || tag === "TH" || tag === "COL") {
    const width = el.getAttribute("width")?.trim();
    if (width && /^\d+(\.\d+)?%?$/.test(width)) css += `width:${width.endsWith("%") ? width : `${width}px`};`;
  }
  if (tag === "FONT") {
    const ink = legacyColour(el.getAttribute("color") ?? "");
    if (ink) css += `color:${ink};`;
  }
  return css;
}

function lookOf(el: Element, env: Env): Look {
  let css = hints(el);
  for (const rule of env.rules) {
    let hit = false;
    try {
      hit = el.matches(rule.selector);
    } catch {
      /* not a selector for this element */
    }
    if (hit) css += `;${rule.css}`;
  }
  const inline = el.getAttribute("style");
  if (inline && RELEVANT.test(inline)) css += `;${tidy(inline)}`;
  if (!css) return PLAIN;
  // Later declarations win, as in the cascade: attributes, then rules from
  // the weakest selector to the strongest, then the element's own style.
  env.probe.setAttribute("style", css);
  const style = env.probe.style;
  const get = (name: string) => style.getPropertyValue(name).trim().toLowerCase();

  const sides = SIDES.map((side): Side => {
    const line = get(`border-${side}-style`);
    if (!line) return undefined;
    const kind = LINES[line];
    if (!kind) return null; // none, hidden
    const width = get(`border-${side}-width`);
    if (width && ZERO.test(width)) return null;
    const thick = /^(thin|medium|thick)$/.test(width) ? width : (lengthOf(width) ?? "medium");
    const ink = colourOf(get(`border-${side}-color`));
    return ink ? `${thick} ${kind} ${ink}` : `${thick} ${kind}`;
  }) as [Side, Side, Side, Side];

  const weight = get("font-weight");
  const slant = get("font-style");
  const deco = get("text-decoration-line") || get("text-decoration");
  const align = get("text-align");
  const valign = get("vertical-align");
  const display = get("display");
  const space = get("white-space") || get("white-space-collapse");
  return {
    hidden: display === "none",
    sides,
    back: colourOf(get("background-color")),
    color: colourOf(get("color")),
    bold: !weight ? null : weight === "bold" || weight === "bolder" || Number(weight) >= 600,
    italic: !slant ? null : slant === "italic" || slant.startsWith("oblique"),
    underline: /\bunderline\b/.test(deco),
    strike: /\bline-through\b/.test(deco),
    align: /^(left|right|center|justify)$/.test(align) ? align : null,
    valign: /^(top|middle|bottom|baseline)$/.test(valign) ? valign : null,
    width: lengthOf(get("width")),
    pre: !space ? null : /^(pre|preserve|break-spaces)/.test(space) && !space.startsWith("pre-line"),
    block: !display ? null : /^(block|flex|grid|list-item|flow-root|table)$/.test(display),
    flex: /^(inline-)?(flex|grid)$/.test(display),
  };
}

// ---- Reading a cell ----

/** Elements whose content is not words to show. */
const UNSEEN = new Set([
  "SCRIPT", "STYLE", "HEAD", "TITLE", "TEMPLATE", "NOSCRIPT", "IFRAME", "OBJECT", "EMBED", "APPLET",
  "SVG", "MATH", "IMG", "PICTURE", "VIDEO", "AUDIO", "CANVAS", "MAP", "INPUT", "SELECT", "TEXTAREA",
  "BUTTON", "LINK", "META", "BASE", "COL", "COLGROUP",
]);
/** Elements that start and end on a line of their own. */
const BLOCKS = new Set([
  "DIV", "P", "LI", "UL", "OL", "DL", "DT", "DD", "BLOCKQUOTE", "FIGURE", "FIGCAPTION", "DETAILS", "SUMMARY", "PRE", "TABLE", "TR", "CAPTION",
  "H1", "H2", "H3", "H4", "H5", "H6", "SECTION", "ARTICLE", "HEADER", "FOOTER", "ADDRESS", "CENTER", "HR",
]);
const BOLD = new Set(["B", "STRONG", "H1", "H2", "H3", "H4", "H5", "H6"]);
const ITALIC = new Set(["I", "EM", "CITE", "VAR", "DFN"]);
const UNDERLINE = new Set(["U", "INS"]);
const STRIKE = new Set(["S", "STRIKE", "DEL"]);
/** Runs of white space, which HTML shows as one space. A hard space counts:
 *  Office pads with them, and here the cell's own alignment does that job. */
const SPACE = /([ \t\n\r\f\u00a0]+)/;

export const sameFmt = (a: Fmt, b: Fmt) =>
  a.bold === b.bold &&
  a.italic === b.italic &&
  a.underline === b.underline &&
  a.strike === b.strike &&
  a.color === b.color &&
  a.back === b.back &&
  a.href === b.href;

function within(tag: string, el: Element, look: Look, fmt: Fmt): Fmt {
  const next = { ...fmt };
  if (BOLD.has(tag)) next.bold = true;
  if (ITALIC.has(tag)) next.italic = true;
  if (UNDERLINE.has(tag)) next.underline = true;
  if (STRIKE.has(tag)) next.strike = true;
  if (look.bold !== null) next.bold = look.bold;
  if (look.italic !== null) next.italic = look.italic;
  if (look.underline) next.underline = true;
  if (look.strike) next.strike = true;
  if (look.color) next.color = look.color;
  if (look.back) next.back = look.back;
  if (tag === "A") next.href = hrefOf(el.getAttribute("href")) ?? next.href;
  return next;
}

/** The lines of text under `root`, each a row of runs that look alike. White
 *  space is folded the way HTML shows it; a table found inside is read as
 *  its words. */
function linesOf(root: Element, base: Fmt, env: Env): Run[][] {
  const lines: Run[][] = [[]];
  let space = false;
  const line = () => lines[lines.length - 1];
  const breakLine = () => {
    lines.push([]);
    space = false;
  };
  const write = (text: string, fmt: Fmt) => {
    for (const piece of text.split(SPACE)) {
      if (!piece) continue;
      if (SPACE.test(piece)) {
        space = true;
        continue;
      }
      const row = line();
      const last = row[row.length - 1];
      // The space between two words is written the way the cell is, not
      // the way a word beside it is: an underline, a link or a highlight
      // then ends where its word does.
      let lead = "";
      if (last && space) {
        if (sameFmt(fmt, base)) lead = " ";
        else if (sameFmt(last, base) || sameFmt(last, fmt)) last.text += " ";
        else row.push({ ...base, text: " " });
      }
      space = false;
      const end = row[row.length - 1];
      if (end && sameFmt(end, fmt)) end.text += lead + piece;
      else row.push({ ...fmt, text: lead + piece });
    }
  };
  const walk = (node: Node, fmt: Fmt) => {
    for (const child of Array.from(node.childNodes)) {
      if (child.nodeType === Node.TEXT_NODE) {
        write(child.nodeValue ?? "", fmt);
        continue;
      }
      if (child.nodeType !== Node.ELEMENT_NODE) continue;
      const el = child as Element;
      const tag = el.tagName.toUpperCase();
      if (UNSEEN.has(tag) || el.hasAttribute("hidden")) continue;
      if (tag === "BR") {
        breakLine();
        continue;
      }
      const look = lookOf(el, env);
      if (look.hidden) continue;
      const block = BLOCKS.has(tag);
      if (block && line().length > 0) breakLine();
      if (tag === "TD" || tag === "TH") space = true;
      walk(el, within(tag, el, look, fmt));
      if (tag === "TD" || tag === "TH") space = true;
      if (block && line().length > 0) breakLine();
    }
  };
  walk(root, base);
  while (lines.length > 0 && lines[lines.length - 1].length === 0) lines.pop();
  while (lines.length > 0 && lines[0].length === 0) lines.shift();
  return lines;
}

// ---- Reading a table ----

const rowsOf = (table: HTMLTableElement) => Array.from(table.rows);

/** How many cells a table has, its own rows only. */
function cellCount(table: HTMLTableElement): number {
  let n = 0;
  for (const row of rowsOf(table)) n += row.cells.length;
  return n;
}

const clamp = (n: number, max: number) => Math.max(1, Math.min(Number.isFinite(n) ? Math.floor(n) : 1, max));

/** A table as it will be kept, or `null` when it is not one worth the name
 *  (fewer than two cells — a single spreadsheet cell is a value, not a
 *  table). */
function readTable(source: HTMLTableElement, env: Env): Table | null {
  const tableLook = lookOf(source, env);
  const framed = Number.parseInt(source.getAttribute("border") ?? "", 10) > 0;
  const rows: Cell[][] = [];
  let count = 0;
  let lined = false;
  const sourceRows = rowsOf(source);
  for (const tr of sourceRows) {
    const rowLook = lookOf(tr, env);
    if (rowLook.hidden) continue;
    const group = tr.parentElement && tr.parentElement !== source ? lookOf(tr.parentElement, env) : PLAIN;
    // What a cell takes from its row, its row group and its table when it
    // says nothing itself — nearest first.
    const over = [rowLook, group, tableLook];
    const inherited = <T>(pick: (look: Look) => T | null): T | null => {
      for (const look of over) {
        const value = pick(look);
        if (value !== null) return value;
      }
      return null;
    };
    const cells: Cell[] = [];
    for (const td of Array.from(tr.cells)) {
      const look = lookOf(td, env);
      if (look.hidden) continue;
      const head = td.tagName === "TH";
      const base: Fmt = {
        bold: look.bold ?? inherited((l) => l.bold) ?? head,
        italic: look.italic ?? inherited((l) => l.italic) ?? false,
        underline: look.underline || over.some((l) => l.underline),
        strike: look.strike || over.some((l) => l.strike),
        color: look.color ?? inherited((l) => l.color),
        back: null,
        href: null,
      };
      // Word says how a cell is aligned on the paragraph inside it.
      const first = td.firstElementChild;
      const inner = first && BLOCKS.has(first.tagName) ? lookOf(first, env).align : null;
      const align = look.align ?? inner ?? inherited((l) => l.align);

      const sides = look.sides.map((side) => (side === undefined && framed ? ATTR_BORDER : (side ?? null)));
      if (sides.some(Boolean)) lined = true;
      const style: Decl[] = [];
      if (sides[0] && sides.every((side) => side === sides[0])) style.push(["border", sides[0]]);
      else sides.forEach((side, i) => side && style.push([`border-${SIDES[i]}`, side]));
      const back = look.back ?? inherited((l) => l.back);
      if (back) style.push(["background-color", back]);
      if (base.color) style.push(["color", base.color]);
      if (base.bold !== head) style.push(["font-weight", base.bold ? "bold" : "normal"]);
      if (base.italic) style.push(["font-style", "italic"]);
      const deco = [base.underline && "underline", base.strike && "line-through"].filter(Boolean).join(" ");
      if (deco) style.push(["text-decoration", deco]);
      if (align) style.push(["text-align", align]);
      const valign = look.valign ?? inherited((l) => l.valign);
      if (valign) style.push(["vertical-align", valign]);
      if (look.width) style.push(["width", look.width]);
      style.push(["padding", PADDING]);

      cells.push({
        head,
        colspan: clamp(td.colSpan, MAX_SPAN),
        rowspan: clamp(td.rowSpan, Math.min(MAX_SPAN, sourceRows.length)),
        style,
        base,
        lines: linesOf(td, base, env),
      });
    }
    count += cells.length;
    rows.push(cells);
  }
  if (count < 2) return null;
  if (!lined) {
    for (const row of rows) for (const cell of row) cell.style.unshift(["border", GRID]);
  }

  let cols: (string | null)[] = [];
  for (const col of Array.from(source.querySelectorAll<HTMLTableColElement>(":scope > colgroup > col"))) {
    const width = lookOf(col, env).width;
    for (let k = clamp(col.span, MAX_SPAN); k > 0 && cols.length < MAX_SPAN; k--) cols.push(width);
  }
  if (!cols.some(Boolean)) cols = [];
  return { cols, rows };
}

// ---- Writing a table out ----

const escapeText = (text: string) => text.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;");
const escapeAttr = (text: string) => escapeText(text).replace(/"/g, "&quot;");
const cssOf = (style: Decl[]) => style.map(([property, value]) => `${property}:${value}`).join(";");

/** What a run needs said about it that its cell does not already say. */
function spanStyle(run: Run, base: Fmt): Decl[] {
  const style: Decl[] = [];
  if (run.color && run.color !== base.color) style.push(["color", run.color]);
  if (run.back) style.push(["background-color", run.back]);
  if (!run.bold && base.bold) style.push(["font-weight", "normal"]);
  if (!run.italic && base.italic) style.push(["font-style", "normal"]);
  return style;
}

function runHtml(run: Run, base: Fmt): string {
  let html = escapeText(run.text);
  if (run.strike && !base.strike) html = `<s>${html}</s>`;
  if (run.underline && !base.underline) html = `<u>${html}</u>`;
  if (run.italic && !base.italic) html = `<i>${html}</i>`;
  if (run.bold && !base.bold) html = `<b>${html}</b>`;
  const style = spanStyle(run, base);
  if (style.length > 0) html = `<span style="${escapeAttr(cssOf(style))}">${html}</span>`;
  if (run.href) html = `<a href="${escapeAttr(run.href)}">${html}</a>`;
  return html;
}

/** A stretch of the body's own text as HTML. */
export const styledHtml = (text: string, fmt: Fmt) =>
  runHtml({ ...fmt, text }, UNSTYLED).replace(/\n/g, "<br>");

/** The same as a node for the editor, in the elements its own editing
 *  commands make, so that they can take the look away again. */
export function styledNode(text: string, fmt: Fmt): Node {
  let node: Node = document.createTextNode(text);
  const wrap = <T extends HTMLElement>(el: T): T => {
    el.appendChild(node);
    node = el;
    return el;
  };
  if (fmt.strike) wrap(document.createElement("s"));
  if (fmt.underline) wrap(document.createElement("u"));
  if (fmt.italic) wrap(document.createElement("i"));
  if (fmt.bold) wrap(document.createElement("b"));
  if (fmt.back) wrap(document.createElement("span")).style.backgroundColor = fmt.back;
  if (fmt.color) wrap(document.createElement("font")).setAttribute("color", fmt.color);
  if (fmt.href) wrap(document.createElement("a")).href = fmt.href;
  return node;
}

// For elements outside any pasted document: no style rules, and a probe that
// belongs to a document nobody sees.
let bare: Env | undefined;
/** How text inside an element of the body looks, in text that looks `fmt`. */
export function fmtWithin(el: Element, fmt: Fmt): Fmt {
  bare ??= { rules: [], probe: document.implementation.createHTMLDocument("").createElement("span") };
  return within(el.tagName.toUpperCase(), el, lookOf(el, bare), fmt);
}

/** A pasted link looks like a link: what the page it came from drew it in is
 *  not the writer's. */
const linked = (fmt: Fmt): Fmt =>
  fmt.href ? { ...fmt, color: null, back: null, underline: false } : fmt;

function tableHtml(table: Table): string {
  let html = '<table style="border-collapse:collapse">';
  if (table.cols.length > 0) {
    html += "<colgroup>";
    for (const width of table.cols) html += width ? `<col style="width:${escapeAttr(width)}">` : "<col>";
    html += "</colgroup>";
  }
  html += "<tbody>";
  for (const row of table.rows) {
    html += "<tr>";
    for (const cell of row) {
      const tag = cell.head ? "th" : "td";
      html += `<${tag}`;
      if (cell.colspan > 1) html += ` colspan="${cell.colspan}"`;
      if (cell.rowspan > 1) html += ` rowspan="${cell.rowspan}"`;
      html += ` style="${escapeAttr(cssOf(cell.style))}">`;
      html += cell.lines.map((runs) => runs.map((run) => runHtml(run, cell.base)).join("")).join("<br>");
      html += `</${tag}>`;
    }
    html += "</tr>";
  }
  return `${html}</tbody></table>`;
}

/** The plain-text version: a line per row, a tab between cells. A line break
 *  inside a cell is a space here — it would otherwise split the row. */
function tableText(table: Table): string {
  return table.rows
    .map((row) =>
      row.map((cell) => cell.lines.map((runs) => runs.map((run) => run.text).join("")).join(" ").trim()).join("\t"),
    )
    .join("\n");
}

const applyStyle = (el: HTMLElement, style: Decl[]) => {
  for (const [property, value] of style) el.style.setProperty(property, value);
};

/** The table as nodes for the editor, made one element at a time. Nothing in
 *  it can be edited, and a link in it goes nowhere: it is a picture of the
 *  table that will be sent. */
function tableDom(table: Table): HTMLTableElement {
  const root = document.createElement("table");
  root.style.setProperty("border-collapse", "collapse");
  if (table.cols.length > 0) {
    const group = document.createElement("colgroup");
    group.contentEditable = "false";
    for (const width of table.cols) {
      const col = document.createElement("col");
      if (width) col.style.setProperty("width", width);
      group.appendChild(col);
    }
    root.appendChild(group);
  }
  const body = document.createElement("tbody");
  body.contentEditable = "false";
  for (const row of table.rows) {
    const tr = document.createElement("tr");
    for (const cell of row) {
      const td = document.createElement(cell.head ? "th" : "td");
      if (cell.colspan > 1) td.colSpan = cell.colspan;
      if (cell.rowspan > 1) td.rowSpan = cell.rowspan;
      applyStyle(td, cell.style);
      cell.lines.forEach((runs, i) => {
        if (i > 0) td.appendChild(document.createElement("br"));
        for (const run of runs) {
          let node: Node = document.createTextNode(run.text);
          const wrap = (tag: string) => {
            const el = document.createElement(tag);
            el.appendChild(node);
            node = el;
            return el;
          };
          if (run.strike && !cell.base.strike) wrap("s");
          if (run.underline && !cell.base.underline) wrap("u");
          if (run.italic && !cell.base.italic) wrap("i");
          if (run.bold && !cell.base.bold) wrap("b");
          const style = spanStyle(run, cell.base);
          if (style.length > 0) applyStyle(wrap("span"), style);
          // No `href`: a click in the composer must not leave the composer.
          if (run.href) wrap("a").title = run.href;
          td.appendChild(node);
        }
      });
      tr.appendChild(td);
    }
    body.appendChild(tr);
  }
  root.appendChild(body);
  return root;
}

// ---- What the rest of the app calls ----

/** Tables already read, by the HTML they were written out as: the editor
 *  asks for the nodes of a table it was just handed as a part. */
const kept = new Map<string, Table>();
/** Tables already read, by the markup they were read from: a draft's HTML is
 *  parsed again on every change made from outside the editor. */
const read = new Map<string, TablePart | null>();
function remember<V>(map: Map<string, V>, key: string, value: V) {
  if (map.size >= 8) map.delete(map.keys().next().value as string);
  map.set(key, value);
}

function partOf(table: Table): TablePart {
  const part = { table: tableHtml(table), text: tableText(table) };
  remember(kept, part.table, table);
  return part;
}

/** A `<table>` found in a draft's stored HTML, read through the same cleaner
 *  as a pasted one. `null` when it is not a table to keep; its words are
 *  then read as text. */
export function storedTable(el: HTMLTableElement): TablePart | null {
  const key = el.outerHTML;
  const known = read.get(key);
  if (known !== undefined) return known;
  const table = el.ownerDocument ? readTable(el, envOf(el.ownerDocument)) : null;
  const part = table ? partOf(table) : null;
  remember(read, key, part);
  return part;
}

/** The nodes that show a table part in the editor. */
export function tableElement(part: TablePart): HTMLTableElement | null {
  let table = kept.get(part.table) ?? null;
  if (!table) {
    const doc = new DOMParser().parseFromString(part.table, "text/html");
    const el = doc.querySelector("table");
    table = el ? readTable(el, envOf(doc)) : null;
    if (table) remember(kept, part.table, table);
  }
  return table ? tableDom(table) : null;
}

export interface Pasted {
  /** The paste in order: stretches of text, and tables. */
  parts: BodyPart[];
  /** A table in it is too large to keep as one; the paste goes in as text. */
  tooBig: boolean;
}

/** Without a table in it, clipboard HTML beyond this goes in as plain text:
 *  a whole book is not pasted for its bold words. */
const MAX_TEXT_PASTE_CHARS = 1_000_000;

let pen: OffscreenCanvasRenderingContext2D | null | undefined;
/** A colour someone chose, `null` for black, white and the greys between,
 *  the bluish and near-black ones web pages write in included: those are
 *  what text and paper are by default wherever it was copied, and would be
 *  wrong on the other of a light and a dark screen. */
export function inkOf(value: string | null): string | null {
  const rgb = rgbOf(value);
  if (!rgb) return null;
  const most = Math.max(...rgb);
  return most - Math.min(...rgb) >= (most < 112 ? 64 : 40)
    ? `#${rgb.map((c) => c.toString(16).padStart(2, "0")).join("")}`
    : null;
}

/** Near white, and not a colour. */
const isLight = (value: string | null) => !inkOf(value) && Math.min(...(rgbOf(value) ?? [0])) > 176;

function rgbOf(value: string | null): number[] | null {
  let hex = value;
  if (hex && !hex.startsWith("#")) {
    pen ??= new OffscreenCanvas(1, 1).getContext("2d");
    if (!pen) return null;
    pen.fillStyle = "#000000";
    pen.fillStyle = hex;
    hex = String(pen.fillStyle);
  }
  return /^#(..)(..)(..)$/.exec(hex ?? "")?.slice(1).map((c) => Number.parseInt(c, 16)) ?? null;
}

/** What Word writes before the words of a list's item: its number, kept as it
 *  is, or a sign from a symbol font that is another letter in every other. */
const isMarker = (el: Element) => /mso-list\s*:\s*ignore/i.test(el.getAttribute("style") ?? "");
function markerOf(el: Element): string {
  const text = (el.textContent ?? "").replace(/[\s\u00a0]+/g, " ").trim();
  let fonts = "";
  for (let at: Element | null = el; at && !BLOCKS.has(at.tagName); at = at.parentElement) fonts += at.getAttribute("style") ?? "";
  for (const inside of Array.from(el.querySelectorAll("[style]"))) fonts += inside.getAttribute("style") ?? "";
  const sign = text.length <= 1 && (/symbol|wingdings|webdings|courier/i.test(fonts) || !/[\p{L}\p{N}]/u.test(text));
  return sign ? "•" : text;
}

/** Whether a paragraph says it has no room above and below it. */
function tight(el: HTMLElement): boolean {
  return ZERO.test(el.style.marginTop) && ZERO.test(el.style.marginBottom);
}

/** What to make of clipboard HTML that holds a table, a list, or text that
 *  looks like more than text. `null` when it holds none of it: the paste is
 *  then the plain text it always was.
 *
 *  Text is taken line by line, with bold, italic, underline, strike, colours
 *  and links; an item of a list is a line with its dot or number in front. A
 *  table (two cells or more) is kept as a table; one inside a cell becomes
 *  that cell's words.
 *
 *  `own` recognizes a table copied out of the editor itself: that one is
 *  pasted as the table it was, not as what the browser wrote on the
 *  clipboard for it (which has the editor's own colours mixed in). */
export function pastedParts(html: string, own?: (el: Element) => TablePart | null): Pasted | null {
  const table = /<table[\s>]/i.test(html);
  if (!html || (!table && html.length > MAX_TEXT_PASTE_CHARS)) return null;
  if (html.length > MAX_PASTE_CHARS) return { parts: [], tooBig: true };
  const doc = new DOMParser().parseFromString(html, "text/html");
  const env = envOf(doc);
  const parts: BodyPart[] = [];
  let worth = false;
  let tooBig = false;
  let lines: Run[][] = [[]];
  let space = false;
  // The dot or number the line starts with, if it does.
  let marker = "";
  const line = () => lines[lines.length - 1];
  const breakLine = () => {
    lines.push([]);
    space = false;
    marker = "";
  };
  /** Whether the line has anything in it but the sign of a list's item. */
  const begun = () => line().length > 1 || (line().length === 1 && line()[0].text !== marker);
  const mark = (sign: string, level: number) => {
    marker = `${"  ".repeat(Math.max(0, level - 1))}${sign} `;
    line().push({ ...UNSTYLED, text: marker });
    worth = true;
  };
  const apart = (el: Element, tag: string, depth: number) =>
    !table &&
    depth === 0 &&
    /^(P|H[1-6]|UL|OL)$/.test(tag) &&
    !/mso/i.test(el.className) &&
    !tight(el as HTMLElement);
  const put = (text: string, fmt: Fmt) => {
    const last = line()[line().length - 1];
    if (last && sameFmt(last, fmt)) last.text += text;
    else line().push({ ...fmt, text });
  };
  const write = (text: string, fmt: Fmt, pre: boolean) => {
    if (pre) {
      text.split(/\r\n?|\n/).forEach((piece, i) => {
        if (i > 0) breakLine();
        if (piece) put(piece, fmt);
      });
      return;
    }
    // Hard spaces stay: outside a table they are how words are lined up.
    for (const piece of text.split(/([ \t\n\r\f]+)/)) {
      if (!piece) continue;
      if (/^[ \t\n\r\f]/.test(piece)) {
        space = true;
        continue;
      }
      // The space between two words that look alike looks like them; any
      // other is plain, so that an underline ends where its word does.
      const last = line()[line().length - 1];
      if (space && last && begun()) put(" ", sameFmt(last, fmt) ? fmt : UNSTYLED);
      space = false;
      put(piece.replace(/\u00a0/g, " "), fmt);
    }
  };
  const flush = () => {
    // Spaces at the end of a line are not there to be seen. A paragraph of
    // nothing else is Word's blank line.
    for (const runs of lines) {
      while (runs.length > 0) {
        const end = runs[runs.length - 1];
        end.text = end.text.trimEnd();
        // The mark above a signature is known by its space.
        if (runs.length === 1 && end.text === "--") end.text = "-- ";
        if (end.text) break;
        runs.pop();
      }
    }
    while (lines.length > 0 && !lines[lines.length - 1].length) lines.pop();
    while (lines.length > 0 && !lines[0].length) lines.shift();
    lines.forEach((runs, i) => {
      if (i > 0) parts.push("\n");
      for (const { text, ...fmt } of runs) {
        // An address that is its own link becomes one again by itself.
        const shown = fmt.href?.replace(/^mailto:/i, "").replace(/\/$/, "");
        if (shown && shown === text.trim().replace(/\/$/, "")) fmt.href = null;
        if (sameFmt(fmt, UNSTYLED)) parts.push(text);
        else {
          parts.push({ run: text, fmt });
          worth = true;
        }
      }
    });
    lines = [[]];
    space = false;
  };
  const walk = (node: Node, fmt: Fmt, pre: boolean, depth: number, flex = false) => {
    const numbered = node instanceof Element && node.tagName === "OL";
    let item = numbered ? Number.parseInt(node.getAttribute("start") ?? "1", 10) || 1 : 0;
    for (const child of Array.from(node.childNodes)) {
      if (tooBig) return;
      if (child.nodeType === Node.TEXT_NODE) {
        write(child.nodeValue ?? "", fmt, pre);
        continue;
      }
      if (child.nodeType !== Node.ELEMENT_NODE) continue;
      const el = child as Element;
      const tag = el.tagName.toUpperCase();
      if (UNSEEN.has(tag) || el.hasAttribute("hidden")) continue;
      if (tag === "BR") {
        breakLine();
        continue;
      }
      if (isMarker(el)) {
        const level = /level(\d)/i.exec(el.closest("p,li,div")?.getAttribute("style") ?? "");
        mark(markerOf(el), Number(level?.[1] ?? 1));
        continue;
      }
      const tabs = /mso-tab-count\s*:\s*(\d)/i.exec(el.getAttribute("style") ?? "");
      if (tabs) {
        put("\t".repeat(Number(tabs[1])), fmt);
        space = false;
        continue;
      }
      const look = lookOf(el, env);
      if (look.hidden) continue;
      const mine = tag === "TABLE" ? (own?.(el) ?? null) : null;
      if (mine) {
        flush();
        parts.push(mine);
        worth = true;
        continue;
      }
      if (tag === "TABLE" && cellCount(el as HTMLTableElement) >= 2) {
        if (el.querySelectorAll("td,th").length > MAX_TABLE_CELLS) {
          tooBig = true;
          return;
        }
        const table = readTable(el as HTMLTableElement, env);
        if (table) {
          const part = partOf(table);
          if (new TextEncoder().encode(part.table).length > MAX_TABLE_BYTES) {
            tooBig = true;
            return;
          }
          // A caption is words about the table: a line of text above it.
          const caption = (el as HTMLTableElement).caption;
          if (caption) {
            if (line().length > 0) breakLine();
            walk(caption, UNSTYLED, false, 0);
          }
          flush();
          parts.push(part);
          worth = true;
          continue;
        }
      }
      const block = tag === "LI" || flex || (look.block ?? BLOCKS.has(tag));
      if (block && begun()) breakLine();
      if (tag === "LI") {
        if (line().length > 0) breakLine();
        item = Number.parseInt(el.getAttribute("value") ?? "", 10) || item;
        mark(numbered ? `${item++}.` : "•", depth);
      }
      const before = lines.length;
      if (tag === "TD" || tag === "TH") space = true;
      const next = within(tag, el, look, fmt);
      // The fill of a whole block is the page it came from; the fill of some
      // words is a highlighter.
      next.back = block ? fmt.back : inkOf(next.back);
      // White on a dark fill goes with it: black would not be read there.
      if (next.back && isLight(next.color)) next.back = null;
      next.color = inkOf(next.color);
      const list = tag === "UL" || tag === "OL";
      walk(el, linked(next), look.pre ?? (pre || tag === "PRE"), depth + (list ? 1 : 0), look.flex);
      if (tag === "TD" || tag === "TH") space = true;
      // An empty paragraph is a blank line someone put there.
      if (tag === "P" && lines.length === before && line().length === 0) breakLine();
      else if (block && (tag === "LI" ? line().length > 0 : begun())) breakLine();
      // Paragraphs of a web page stand apart; those of Word and Outlook only
      // where a blank one is between them.
      if (apart(el, tag, depth) && lines.length > before) breakLine();
    }
  };
  walk(doc.body, UNSTYLED, false, 0);
  if (tooBig) return { parts: [], tooBig: true };
  flush();
  return worth ? { parts, tooBig: false } : null;
}
