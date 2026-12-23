<script lang="ts">
  // The body of a message being written (fork addition — see
  // pcg/寫信格式設計.md). It looks and types like the textarea it replaced, and
  // can hold one thing a textarea cannot: an image, in the text, at the caret.
  //
  // The element is `contenteditable="plaintext-only"`: Enter is a line break,
  // a paste is the plain text of what was copied, undo/redo, spell check and
  // the input method are the browser's own. Images and pasted tables are the
  // only elements ever put into it, and they are put there by `insertImage`
  // and `insertTable`. A table is one thing, like an image: the caret goes
  // before or after it, never into it.
  //
  // On every change it hands its parent the body twice: as plain text, and as
  // HTML — which is `null` unless there is an image or a table (see
  // lib/bodyHtml.ts).
  import {
    draftImageUrl,
    htmlToParts,
    isTable,
    partsToHtml,
    partsToText,
    readParts,
    registerTable,
    shownTable,
    type BodyPart,
    type TablePart,
  } from "../lib/bodyHtml";
  import { tableElement } from "../lib/tableClean";

  let {
    draftId,
    text,
    html,
    placeholder = "",
    onchange,
  }: {
    draftId: number;
    /** The body as plain text. */
    text: string;
    /** The body as HTML when it holds an image or a table, else null. */
    html: string | null;
    placeholder?: string;
    onchange: (text: string, html: string | null) => void;
  } = $props();

  let el = $state<HTMLDivElement | null>(null);
  let empty = $state(true);
  // What the element is showing, as last read from it or written to it. A
  // change to `text`/`html` that matches is our own report coming back.
  let shownText: string | null = null;
  let shownHtml: string | null = null;
  // An input method is mid-word (注音, 倉頡, pinyin…): the text under the
  // caret is its working copy, and replacing it would eat the word.
  let composing = false;

  function imageNode(cid: string): HTMLImageElement {
    const img = document.createElement("img");
    img.src = draftImageUrl(draftId, cid);
    img.dataset.cid = cid;
    img.alt = "";
    // Dragging it would move it as text, i.e. delete it.
    img.draggable = false;
    return img;
  }

  const TABLES = "table[data-table]";
  // Tables whose rows are in place. One that is not is the empty shell
  // `insertTable` asked the browser for.
  const filled = new WeakSet<Element>();

  /** Put a table's rows into its element. Only the rows are locked: with the
   *  table element itself left editable, the browser treats it as one thing
   *  in the text — a caret before and after it, selected and deleted whole. */
  function fill(table: HTMLTableElement, part: TablePart): boolean {
    const built = tableElement(part);
    if (!built) return false;
    table.replaceChildren(...Array.from(built.childNodes));
    table.style.borderCollapse = "collapse";
    table.dataset.table = registerTable(part);
    // Dragging it would move it as text, i.e. delete it.
    table.draggable = false;
    filled.add(table);
    return true;
  }

  /** The node that shows a table: the one already on screen when there is
   *  one (`taken` holds those spoken for), else a new one. */
  function tableNode(part: TablePart, taken: Set<Node>): Node {
    const key = registerTable(part);
    for (const table of Array.from(el?.querySelectorAll<HTMLTableElement>(TABLES) ?? [])) {
      if (table.dataset.table === key && filled.has(table) && !taken.has(table)) {
        taken.add(table);
        return table;
      }
    }
    const table = document.createElement("table");
    taken.add(table);
    // Its rows, should the table not survive a second cleaning (it always
    // has: it was cleaned to get here).
    return fill(table, part) ? table : document.createTextNode(part.text);
  }

  /** Put a body on screen, from outside: the draft as loaded, or text written
   *  by something other than the keyboard (the AI co-author). */
  function show(t: string, h: string | null) {
    if (!el) return;
    const parts: BodyPart[] = h !== null ? htmlToParts(h) : t ? [t] : [];
    const taken = new Set<Node>();
    const nodes = parts.map((p) =>
      typeof p === "string"
        ? document.createTextNode(p)
        : isTable(p)
          ? tableNode(p, taken)
          : imageNode(p.cid),
    );
    // A line break at the very end shows no line after it unless something
    // follows — the same spare one the browser adds when Enter is pressed.
    const last = nodes.at(-1);
    if (last instanceof Text && last.data.endsWith("\n")) last.data += "\n";
    el.replaceChildren(...nodes);
    shownText = t;
    shownHtml = h;
    empty = parts.length === 0;
  }

  /** Read the body back off the element and report it if it changed. */
  function read() {
    if (!el) return;
    const parts = readParts(el, (img) => img.dataset.cid ?? null, true);
    empty = parts.length === 0;
    const t = partsToText(parts);
    const h = partsToHtml(parts);
    if (t === shownText && h === shownHtml) return;
    shownText = t;
    shownHtml = h;
    onchange(t, h);
  }

  $effect(() => {
    const t = text;
    const h = html;
    if (!el || composing) return;
    if (t !== shownText || h !== shownHtml) show(t, h);
  });

  function caretToEnd() {
    if (!el) return;
    const range = document.createRange();
    const last = el.lastChild;
    if (last instanceof Text && last.data.endsWith("\n")) {
      // Before the spare line break, not after it.
      range.setStart(last, last.data.length - 1);
    } else {
      range.selectNodeContents(el);
      range.collapse(false);
    }
    range.collapse(true);
    const sel = window.getSelection();
    sel?.removeAllRanges();
    sel?.addRange(range);
  }

  /** Whether an event's target is inside the body. */
  export function contains(node: EventTarget | null): boolean {
    return !!el && node instanceof Node && el.contains(node);
  }

  /** Move the caret to the text under a point on screen (a drop). */
  export function caretAt(x: number, y: number) {
    if (!el) return;
    el.focus();
    const range = document.caretRangeFromPoint?.(x, y);
    if (range && el.contains(range.startContainer)) {
      const sel = window.getSelection();
      sel?.removeAllRanges();
      sel?.addRange(range);
    } else {
      caretToEnd();
    }
  }

  /** Put an image staged on the draft into the text, at the caret. */
  export function insertImage(cid: string) {
    if (!el) return;
    const sel = window.getSelection();
    if (!sel || sel.rangeCount === 0 || !el.contains(sel.anchorNode)) {
      el.focus();
      caretToEnd();
    }
    // The one edit plain-text editing has no command for. Made as an editing
    // command all the same — with the element rich for just this call — so
    // that undo and redo treat the image like anything typed.
    const img = imageNode(cid);
    el.contentEditable = "true";
    const done = document.execCommand("insertHTML", false, img.outerHTML);
    el.contentEditable = "plaintext-only";
    if (!done) {
      const range = window.getSelection()?.getRangeAt(0);
      if (!range) return;
      range.deleteContents();
      range.insertNode(img);
      range.setStartAfter(img);
      range.collapse(true);
    }
    read();
  }

  /** Put the caret right after a node of the body. */
  function caretAfter(node: Node) {
    const range = document.createRange();
    range.setStartAfter(node);
    range.collapse(true);
    const sel = window.getSelection();
    sel?.removeAllRanges();
    sel?.addRange(range);
  }

  /** Put a cleaned table into the text, at the caret. */
  export function insertTable(part: TablePart) {
    if (!el) return;
    const sel = window.getSelection();
    if (!sel || sel.rangeCount === 0 || !el.contains(sel.anchorNode)) {
      el.focus();
      caretToEnd();
    }
    const key = registerTable(part);
    // As for an image: an editing command, so that undo and redo know it.
    // What the command is given is an empty shell — handed the cells as
    // markup, the browser "tidies" their styles against the text around
    // them — and the rows are put into it afterwards, node by node.
    el.contentEditable = "true";
    const done = document.execCommand(
      "insertHTML",
      false,
      `<table data-table="${key}"><tbody><tr><td>&nbsp;</td></tr></tbody></table>`,
    );
    el.contentEditable = "plaintext-only";
    let table = done
      ? Array.from(el.querySelectorAll<HTMLTableElement>(TABLES)).find(
          (t) => t.dataset.table === key && !filled.has(t),
        )
      : undefined;
    if (table) {
      fill(table, part);
    } else {
      const range = window.getSelection()?.getRangeAt(0);
      if (!range) return;
      table = document.createElement("table");
      if (!fill(table, part)) return;
      range.deleteContents();
      range.insertNode(table);
    }
    caretAfter(table);
    read();
  }

  /** Put what was pasted into the text, at the caret, in order: stretches
   *  of plain text as if typed, tables as tables. */
  export function insertParts(parts: BodyPart[]) {
    if (!el) return;
    const sel = window.getSelection();
    if (!sel || sel.rangeCount === 0 || !el.contains(sel.anchorNode)) {
      el.focus();
      caretToEnd();
    }
    for (const part of parts) {
      if (isTable(part)) {
        insertTable(part);
      } else if (typeof part === "string") {
        // Line by line, each line end the one Enter makes here: a line end
        // inside inserted text would start a paragraph element instead.
        part.split("\n").forEach((line, i) => {
          if (i > 0) document.execCommand("insertLineBreak");
          if (line) document.execCommand("insertText", false, line);
        });
      }
    }
  }

  // ---- A table is one thing ----
  // Everything below does nothing at all in a body without a table.

  /** The table right before (`-1`) or after (`1`) a caret, if any. */
  function tableBeside(side: -1 | 1): HTMLTableElement | null {
    const sel = window.getSelection();
    if (!el || !sel || !sel.isCollapsed) return null;
    const node = sel.anchorNode;
    const offset = sel.anchorOffset;
    let next: Node | null;
    if (node === el) {
      next = el.childNodes[side < 0 ? offset - 1 : offset] ?? null;
    } else if (node instanceof Text && node.parentNode === el) {
      if (side < 0 ? offset !== 0 : offset !== node.data.length) return null;
      next = side < 0 ? node.previousSibling : node.nextSibling;
    } else {
      return null;
    }
    while (next instanceof Text && next.data === "") {
      next = side < 0 ? next.previousSibling : next.nextSibling;
    }
    return next instanceof HTMLTableElement && next.matches(TABLES) ? next : null;
  }

  function selectTable(table: Element) {
    const range = document.createRange();
    range.selectNode(table);
    const sel = window.getSelection();
    sel?.removeAllRanges();
    sel?.addRange(range);
  }

  /** A click on a table selects all of it: there is no place inside for a
   *  caret, and typing or Delete then acts on the whole table. */
  function onTableMouseDown(e: MouseEvent) {
    const table = e.target instanceof Element ? e.target.closest(TABLES) : null;
    if (!el || !table || table.parentNode !== el) return;
    e.preventDefault();
    el.focus();
    selectTable(table);
  }

  /** Backspace right after a table, or Delete right before it, takes the
   *  table out — as it does a picture. (Left alone, the browser does nothing
   *  for the one and only selects the table for the other.) */
  function onTableDelete(e: InputEvent) {
    if (!el || composing || e.isComposing) return;
    const side =
      e.inputType === "deleteContentBackward" || e.inputType === "deleteWordBackward"
        ? -1
        : e.inputType === "deleteContentForward" || e.inputType === "deleteWordForward"
          ? 1
          : 0;
    if (side === 0 || !el.querySelector(TABLES)) return;
    const table = tableBeside(side);
    if (!table) return;
    e.preventDefault();
    selectTable(table);
    // An editing command: Ctrl+Z brings the table back.
    document.execCommand("delete");
  }

  /** Mark the tables a selection takes in, so that one reads as one thing —
   *  and give its rows back to a table that undo or redo returned empty. */
  function onSelectionChange() {
    if (!el || composing) return;
    const tables = el.querySelectorAll<HTMLTableElement>(TABLES);
    if (tables.length === 0) return;
    const sel = window.getSelection();
    for (const table of Array.from(tables)) {
      if (!filled.has(table)) {
        const part = shownTable(table);
        if (part) fill(table, part);
      }
      table.classList.toggle("picked", !!sel && !sel.isCollapsed && sel.containsNode(table, false));
    }
  }

  $effect(() => {
    const node = el;
    if (!node) return;
    node.addEventListener("mousedown", onTableMouseDown);
    node.addEventListener("beforeinput", onTableDelete);
    document.addEventListener("selectionchange", onSelectionChange);
    return () => {
      node.removeEventListener("mousedown", onTableMouseDown);
      node.removeEventListener("beforeinput", onTableDelete);
      document.removeEventListener("selectionchange", onSelectionChange);
    };
  });
</script>

<div
  bind:this={el}
  class="body"
  class:empty
  contenteditable="plaintext-only"
  role="textbox"
  tabindex="0"
  aria-multiline="true"
  aria-label={placeholder}
  data-placeholder={placeholder}
  spellcheck="true"
  oninput={read}
  oncompositionstart={() => (composing = true)}
  oncompositionend={() => {
    composing = false;
    read();
    // Anything that arrived from outside while the word was being composed.
    if (text !== shownText || html !== shownHtml) show(text, html);
  }}
></div>

<style>
  .body {
    flex: 1;
    min-height: 0;
    overflow-y: auto;
    /* Lines break where they were typed and wrap where they must, as in a
       textarea. */
    white-space: pre-wrap;
    overflow-wrap: break-word;
    /* Each line runs (and aligns) the way its own first letter does, so a
       Persian reply above an English quote reads right in both. */
    unicode-bidi: plaintext;
    padding: 16px 20px;
    font-size: 14px;
    line-height: 1.6;
    user-select: text;
    cursor: text;
    outline: none;
  }
  /* The placeholder takes no room, so the caret sits where the first letter
     will go. `darkgray` is the browser's own placeholder colour — what the
     other fields of the form show theirs in. */
  .body.empty::before {
    content: attr(data-placeholder);
    float: left;
    height: 0;
    color: darkgray;
    pointer-events: none;
  }
  .body :global(img) {
    max-width: 100%;
    height: auto;
    vertical-align: bottom;
  }
  /* A pasted table. Nothing about text is set on the table element itself:
     what replaces a selected table is typed in the style found there, and
     that must be the body's own. A table too wide for the window scrolls the
     body sideways. */
  .body :global(table[data-table]) {
    margin: 2px 0;
    cursor: default;
  }
  .body :global(table[data-table] td),
  .body :global(table[data-table] th) {
    white-space: normal;
  }
  /* On a dark theme a table is shown as it will be read — on white, in
     black: its own fills and text colours were chosen for a white page. */
  :global(:root[data-theme$="-dark"]) .body :global(table[data-table] td),
  :global(:root[data-theme$="-dark"]) .body :global(table[data-table] th) {
    background-color: #fff;
    color: #000;
  }
  .body :global(table[data-table] a) {
    color: #0b57d0;
    text-decoration: underline;
  }
  /* Selected: one thing, not rows of words. */
  .body :global(table[data-table].picked) {
    outline: 2px solid var(--text-dim);
    outline-offset: 1px;
  }
</style>
