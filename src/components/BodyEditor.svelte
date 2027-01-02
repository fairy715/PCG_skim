<script lang="ts">
  // The body of a message being written (fork addition — see
  // pcg/寫信格式設計.md). It looks and types like the textarea it replaced, and
  // can hold what a textarea cannot: an image, in the text, at the caret; a
  // table; words that are bold or red.
  //
  // The element is `contenteditable="plaintext-only"`: Enter is a line break,
  // a paste is the plain text of what was copied, undo/redo, spell check and
  // the input method are the browser's own. Images, pasted tables and the
  // look of words are the only elements ever put into it, by `insertImage`,
  // `insertTable`, `insertText` and `format` — each an editing command of the
  // browser's, given while the element is rich for just that call. A table is
  // one thing, like an image: the caret goes before or after it, never into
  // it.
  //
  // On every change it hands its parent the body twice: as plain text, and as
  // HTML — which is `null` unless there is more in it than text (see
  // lib/bodyHtml.ts).
  import {
    draftImageUrl,
    htmlToParts,
    isTable,
    isText,
    partsToHtml,
    partsToText,
    readParts,
    registerTable,
    shownTable,
    type BodyPart,
    type TablePart,
  } from "../lib/bodyHtml";
  import { t } from "../lib/i18n/index.svelte";
  import { inkOf, styledNode, tableElement } from "../lib/tableClean";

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
    /** The body as HTML when there is more in it than text, else null. */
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
          : isText(p)
            ? styledNode(p.run, p.fmt)
            : imageNode(p.cid),
    );
    // A line break at the very end shows no line after it unless something
    // follows — the same spare one the browser adds when Enter is pressed.
    el.replaceChildren(...nodes);
    const last = lastText();
    if (last?.data.endsWith("\n")) last.data += "\n";
    shownText = t;
    shownHtml = h;
    empty = parts.length === 0;
  }

  /** The text the body ends with, whatever it looks like; `null` when it ends
   *  with an image or a table. */
  function lastText(): Text | null {
    let node: Node | null | undefined = el?.lastChild;
    while (node instanceof HTMLElement && !node.matches(TABLES)) node = node.lastChild;
    return node instanceof Text ? node : null;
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
    const last = lastText();
    if (last?.data.endsWith("\n")) {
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

  /** Give an editing command that plain-text editing does not have: with the
   *  element rich for just this call. Undo and redo then treat what it did
   *  like anything typed. */
  function rich(command: string, value?: string): boolean {
    if (!el) return false;
    el.contentEditable = "true";
    const done = document.execCommand(command, false, value);
    el.contentEditable = "plaintext-only";
    return done;
  }

  // ---- The look of words ----

  const RED = "#d00000";
  /** The colour text has here anyway: given that, the browser takes the
   *  colour it put on a word away again. */
  const plainInk = () => (el ? getComputedStyle(el).color : "");

  type Look = "bold" | "italic" | "underline" | "red";
  const has = (look: Look) =>
    look === "red"
      ? inkOf(document.queryCommandValue("foreColor")) === RED
      : document.queryCommandState(look);

  /** Make the selected words bold, italic, underlined or red — or no longer,
   *  if they are. With nothing selected it holds for what is typed next. */
  function format(look: Look) {
    if (!el || composing || !el.contains(document.activeElement)) return;
    if (look === "red") rich("foreColor", has("red") ? plainInk() : RED);
    else rich(look);
    read();
    if (bar) placeBar();
  }

  /** What is typed next has no look, whatever the caret stands beside. */
  function typePlain() {
    // (Of two lines on one word the browser takes only one away: the one
    // left is the underline, which has a key.)
    for (const look of ["bold", "italic", "underline", "strikeThrough"]) {
      if (document.queryCommandState(look)) rich(look);
    }
    if (inkOf(document.queryCommandValue("foreColor"))) rich("foreColor", plainInk());
    if (inkOf(document.queryCommandValue("backColor"))) {
      document.execCommand("styleWithCSS", false, "true");
      rich("hiliteColor", "initial");
      document.execCommand("styleWithCSS", false, "false");
    }
  }

  // H: 紅, hóng.
  const KEYS: Record<string, Look> = { KeyB: "bold", KeyI: "italic", KeyU: "underline" };
  function onKeyDown(e: KeyboardEvent) {
    if (!(e.ctrlKey || e.metaKey) || e.altKey) return;
    const look = e.shiftKey ? (e.code === "KeyH" ? "red" : undefined) : KEYS[e.code];
    if (!look) return;
    e.preventDefault();
    format(look);
  }

  // The buttons for it stand by the words that were selected, and are gone
  // with the selection.
  const LOOKS: { look: Look; sign: string; key: string }[] = [
    { look: "bold", sign: "B", key: " (Ctrl+B)" },
    { look: "italic", sign: "I", key: " (Ctrl+I)" },
    { look: "underline", sign: "U", key: " (Ctrl+U)" },
    { look: "red", sign: "A", key: " (Ctrl+Shift+H)" },
  ];
  const BAR = { width: 132, height: 34 };
  let bar = $state<{ x: number; y: number; on: Look[] } | null>(null);
  let pressing = false;

  function placeBar() {
    const sel = window.getSelection();
    if (
      !el ||
      !sel ||
      sel.isCollapsed ||
      composing ||
      pressing ||
      document.activeElement !== el ||
      !el.contains(sel.anchorNode) ||
      !sel.toString().trim()
    ) {
      bar = null;
      return;
    }
    const range = sel.getRangeAt(0);
    const only = range.cloneContents().childNodes;
    if (only.length === 1 && only[0] instanceof HTMLTableElement) {
      bar = null;
      return;
    }
    const rects = Array.from(range.getClientRects()).filter((r) => r.width > 0);
    const box = el.getBoundingClientRect();
    const seen = rects.filter((r) => r.bottom > box.top && r.top < box.bottom);
    if (seen.length === 0) {
      bar = null;
      return;
    }
    const first = seen[0];
    const last = seen[seen.length - 1];
    // Over the first line of it; under the last where there is no room.
    let y = first.top - BAR.height - 6;
    if (y < 4) y = Math.min(last.bottom + 6, box.bottom - BAR.height - 6);
    bar = {
      x: Math.max(box.left + 6, Math.min(first.left, box.right - BAR.width - 6)),
      y,
      on: LOOKS.map((l) => l.look).filter(has),
    };
  }

  $effect(() => {
    const node = el;
    if (!node) return;
    const down = (e: PointerEvent) => {
      if (e.target instanceof Element && e.target.closest(".looks")) return;
      pressing = true;
      bar = null;
    };
    const up = () => {
      if (!pressing) return;
      pressing = false;
      // The click that ends a selection clears it only after this.
      setTimeout(placeBar);
    };
    const hide = () => (bar = null);
    const selected = () => placeBar();
    document.addEventListener("pointerdown", down, true);
    document.addEventListener("pointerup", up, true);
    document.addEventListener("pointercancel", up, true);
    document.addEventListener("selectionchange", selected);
    node.addEventListener("blur", hide);
    // The form around the body scrolls too.
    document.addEventListener("scroll", hide, true);
    window.addEventListener("resize", hide);
    return () => {
      document.removeEventListener("pointerdown", down, true);
      document.removeEventListener("pointerup", up, true);
      document.removeEventListener("pointercancel", up, true);
      document.removeEventListener("selectionchange", selected);
      node.removeEventListener("blur", hide);
      document.removeEventListener("scroll", hide, true);
      window.removeEventListener("resize", hide);
    };
  });

  /** A link in a letter being written is words to edit, not a way out. */
  function onLinkClick(e: MouseEvent) {
    if (e.target instanceof Element && e.target.closest("a")) e.preventDefault();
  }

  /** Make sure there is a caret in the body: at its end if it is elsewhere. */
  function needCaret() {
    const sel = window.getSelection();
    if (sel && sel.rangeCount > 0 && el?.contains(sel.anchorNode)) return;
    el?.focus();
    caretToEnd();
  }

  /** Where the caret is, or the words that are selected. It keeps its place
   *  in the text while that is written on. */
  export function spot(): Range | null {
    const sel = window.getSelection();
    if (!sel || sel.rangeCount === 0 || !el?.contains(sel.anchorNode)) return null;
    return sel.getRangeAt(0).cloneRange();
  }

  /** Put an image staged on the draft into the text: at `at`, where the caret
   *  was when it was pasted, or else where it is. */
  export function insertImage(cid: string, at: Range | null = null) {
    if (!el) return;
    const sel = window.getSelection();
    const now = spot();
    const moved =
      !!at && el.contains(at.startContainer) &&
      (!now || document.activeElement !== el ||
        now.compareBoundaryPoints(Range.START_TO_START, at) !== 0 ||
        now.compareBoundaryPoints(Range.END_TO_END, at) !== 0);
    if (!moved || !at || !sel) {
      putImage(cid);
      return;
    }
    // The writer has gone on: the picture goes where it was meant to, and
    // they stay where they are.
    const active = document.activeElement;
    at.collapse(false);
    el.focus();
    sel.removeAllRanges();
    sel.addRange(at);
    putImage(cid);
    if (active instanceof HTMLElement && active !== el) active.focus();
    else if (now) {
      sel.removeAllRanges();
      sel.addRange(now);
    }
  }

  function putImage(cid: string) {
    if (!el) return;
    needCaret();
    const img = imageNode(cid);
    if (!rich("insertHTML", img.outerHTML)) {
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
    needCaret();
    const key = registerTable(part);
    // As for an image: an editing command, so that undo and redo know it.
    // What the command is given is an empty shell — handed the cells as
    // markup, the browser "tidies" their styles against the text around
    // them — and the rows are put into it afterwards, node by node.
    const done = rich(
      "insertHTML",
      `<table data-table="${key}"><tbody><tr><td>&nbsp;</td></tr></tbody></table>`,
    );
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

  /** Put a stretch of text into the text, at the caret. */
  function insertText(parts: BodyPart[]) {
    // All of it in one command: one Ctrl+Z takes back the paste, and only
    // that, and a long one is read back once, not line by line.
    const box = document.createElement("div");
    for (const p of parts) {
      if (typeof p === "string") box.append(p);
      else if (isText(p) && !isTable(p)) box.append(styledNode(p.run, p.fmt));
    }
    rich("insertHTML", box.innerHTML);
    // What is typed next is the writer's own.
    typePlain();
    read();
  }

  /** Put what was pasted into the text, at the caret, in order: text as it
   *  looked, tables as tables. */
  export function insertParts(parts: BodyPart[]) {
    if (!el) return;
    needCaret();
    let words: BodyPart[] = [];
    for (const part of parts) {
      if (!isTable(part)) {
        words.push(part);
        continue;
      }
      if (words.length > 0) insertText(words);
      words = [];
      insertTable(part);
    }
    if (words.length > 0) insertText(words);
  }

  // ---- A table is one thing ----
  // Everything below does nothing at all in a body without a table.

  /** The table right before (`-1`) or after (`1`) a caret, if any. */
  function tableBeside(side: -1 | 1): HTMLTableElement | null {
    const sel = window.getSelection();
    if (!el || !sel || !sel.isCollapsed) return null;
    const beside = (n: Node) => (side < 0 ? n.previousSibling : n.nextSibling);
    let node: Node | null = sel.anchorNode;
    const offset = sel.anchorOffset;
    let next: Node | null;
    if (node === el) {
      next = el.childNodes[side < 0 ? offset - 1 : offset] ?? null;
    } else if (node instanceof Text && el.contains(node)) {
      if (side < 0 ? offset !== 0 : offset !== node.data.length) return null;
      // Bold or red words end where the element they are in does.
      while (node && !beside(node) && node.parentNode !== el) node = node.parentNode;
      next = node ? beside(node) : null;
    } else {
      return null;
    }
    while (next instanceof Text && next.data === "") next = beside(next);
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
    if (!el || !table || !el.contains(table)) return;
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
    node.addEventListener("click", onLinkClick);
    node.addEventListener("auxclick", onLinkClick);
    node.addEventListener("beforeinput", onTableDelete);
    document.addEventListener("selectionchange", onSelectionChange);
    return () => {
      node.removeEventListener("mousedown", onTableMouseDown);
      node.removeEventListener("click", onLinkClick);
      node.removeEventListener("auxclick", onLinkClick);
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
  oninput={() => {
    read();
    // All of it deleted, and begun anew: not in the bold of what is gone.
    if (empty && !composing) typePlain();
  }}
  onkeydown={onKeyDown}
  oncompositionstart={() => (composing = true)}
  oncompositionend={() => {
    composing = false;
    read();
    // Anything that arrived from outside while the word was being composed.
    if (text !== shownText || html !== shownHtml) show(text, html);
  }}
></div>

{#if bar}
  <div class="looks" role="toolbar" style:left="{bar.x}px" style:top="{bar.y}px">
    {#each LOOKS as { look, sign, key } (look)}
      <!-- Pressed without taking the selection away from the words. -->
      <button
        type="button"
        tabindex="-1"
        class={look}
        class:on={bar.on.includes(look)}
        aria-pressed={bar.on.includes(look)}
        title={t(`compose.look_${look}`) + key}
        onmousedown={(e) => e.preventDefault()}
        onclick={() => format(look)}
      >{sign}</button>
    {/each}
  </div>
{/if}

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
  .looks {
    position: fixed;
    z-index: 20;
    display: flex;
    gap: 2px;
    padding: 3px;
    background: var(--surface-raised);
    border: 1px solid var(--hairline-strong);
    border-radius: var(--radius-s);
    box-shadow: var(--shadow-pop);
  }
  .looks button {
    width: 29px;
    height: 26px;
    font-size: 14px;
    color: var(--text);
    border-radius: var(--radius-s);
  }
  .looks button:hover {
    background: var(--hover);
  }
  .looks button.on {
    background: var(--selected);
  }
  .looks .bold {
    font-weight: 700;
  }
  .looks .italic {
    font-style: italic;
  }
  .looks .underline {
    text-decoration: underline;
  }
  .looks .red {
    color: #d00000;
    font-weight: 700;
  }
  .body :global(a) {
    color: #0b57d0;
    text-decoration: underline;
    cursor: text;
  }
  /* Colours are chosen for a white page: on a dark one they are shown
     lighter, and highlighted words dark on their own light fill. */
  :global(:root[data-theme$="-dark"]) .body :global(font[color]),
  :global(:root[data-theme$="-dark"]) .looks .red {
    filter: brightness(1.5);
  }
  :global(:root[data-theme$="-dark"]) .body :global(a) {
    color: #8ab4f8;
  }
  :global(:root[data-theme$="-dark"]) .body :global(span[style]),
  :global(:root[data-theme$="-dark"]) .body :global(span[style] *) {
    color: #17171b;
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
