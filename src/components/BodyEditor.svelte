<script lang="ts">
  // The body of a message being written (fork addition — see
  // pcg/寫信格式設計.md). It looks and types like the textarea it replaced, and
  // can hold one thing a textarea cannot: an image, in the text, at the caret.
  //
  // The element is `contenteditable="plaintext-only"`: Enter is a line break,
  // a paste is the plain text of what was copied, undo/redo, spell check and
  // the input method are the browser's own. Images are the only elements ever
  // put into it, and they are put there by `insertImage`.
  //
  // On every change it hands its parent the body twice: as plain text, and as
  // HTML — which is `null` unless there is an image (see lib/bodyHtml.ts).
  import {
    draftImageUrl,
    htmlToParts,
    partsToHtml,
    partsToText,
    readParts,
    type BodyPart,
  } from "../lib/bodyHtml";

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
    /** The body as HTML when it holds an image, else null. */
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

  /** Put a body on screen, from outside: the draft as loaded, or text written
   *  by something other than the keyboard (the AI co-author). */
  function show(t: string, h: string | null) {
    if (!el) return;
    const parts: BodyPart[] = h !== null ? htmlToParts(h) : t ? [t] : [];
    const nodes = parts.map((p) =>
      typeof p === "string" ? document.createTextNode(p) : imageNode(p.cid),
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
</style>
