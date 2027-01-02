<script lang="ts">
  // Address field with autocomplete over every address in the mailbox.
  // Addresses are separated by commas or semicolons, full-width ones too
  // (`parse_recipients` in smtp.rs reads them all); only the segment being
  // typed (after the last one) drives the suggestions, so picking one and typing again
  // keeps adding recipients. Fork addition: colleagues from the company
  // directory join the list a moment later, below what the mailbox knows.
  import { api, type AddressSuggestion } from "../lib/api";

  let {
    value = $bindable(""),
    onchange,
  }: { value: string; onchange?: () => void } = $props();

  // A textarea, not an input (fork addition): a long recipient list wraps
  // onto more lines instead of scrolling out of sight to the right.
  let inputEl: HTMLTextAreaElement | undefined = $state();
  let local = $state<AddressSuggestion[]>([]);
  let directory = $state<AddressSuggestion[]>([]);
  const items = $derived([
    ...local,
    ...directory.filter((d) => !local.some((l) => l.addr.toLowerCase() === d.addr.toLowerCase())),
  ]);
  let open = $state(false);
  let active = $state(0);
  /** The arrow keys were used: the line that is marked is the one wanted. */
  let chosen = false;
  let timer: ReturnType<typeof setTimeout> | null = null;
  let dirTimer: ReturnType<typeof setTimeout> | null = null;
  let seq = 0;
  // The directory is a network round trip: asked once typing pauses, and
  // only for two characters or more.
  const DIRECTORY_DELAY = 300;

  function split(): { head: string; tail: string } {
    const i = Math.max(...[",", ";", "，", "；", "、"].map((c) => value.lastIndexOf(c)));
    return i === -1
      ? { head: "", tail: value }
      : { head: value.slice(0, i + 1), tail: value.slice(i + 1) };
  }

  function onInput() {
    // A pasted list one-per-line goes on one line: a newline is never part of
    // an address. (Not with commas: a name may have one of its own.)
    if (/[\r\n]/.test(value)) value = value.replace(/\s*[\r\n]+\s*/g, "; ");
    onchange?.();
    chosen = false;
    const q = split().tail.trim();
    if (timer) clearTimeout(timer);
    if (dirTimer) clearTimeout(dirTimer);
    const request = ++seq;
    if (q.length === 0) {
      open = false;
      return;
    }
    const notYetAdded = (list: AddressSuggestion[]) => {
      const already = split().head.toLowerCase();
      return list.filter((s) => !already.includes(s.addr.toLowerCase()));
    };
    timer = setTimeout(async () => {
      const res = await api.suggestAddresses(q).catch(() => []);
      if (request !== seq) return; // a newer keystroke superseded this one
      local = notYetAdded(res);
      askedFor = q;
      directory = [];
      active = 0;
      open = items.length > 0;
    }, 120);
    if (Array.from(q).length < 2) return;
    dirTimer = setTimeout(async () => {
      const res = await api.searchDirectory(q).catch(() => []);
      if (request !== seq) return;
      directory = notYetAdded(res);
      open = items.length > 0;
    }, DIRECTORY_DELAY);
  }

  /** What the open list was asked for. */
  let askedFor = "";

  /** Enter or Tab before the list has caught up with what is typed: the first
   *  of the list that belongs to it. */
  async function pickFirst(q: string) {
    const request = ++seq;
    if (timer) clearTimeout(timer);
    if (dirTimer) clearTimeout(dirTimer);
    open = false;
    const [first] = await api.suggestAddresses(q).catch(() => []);
    if (request === seq && first) pick(first);
  }

  function pick(s: AddressSuggestion) {
    const { head } = split();
    value = head ? `${head.trimEnd()} ${s.addr}, ` : `${s.addr}, `;
    open = false;
    onchange?.();
    inputEl?.focus();
  }

  function onKeydown(e: KeyboardEvent) {
    // Enter never breaks the line: the field only looks multi-line.
    if (!open) {
      if (e.key === "Enter" && !e.ctrlKey && !e.metaKey) e.preventDefault();
      return;
    }
    switch (e.key) {
      case "ArrowDown":
        e.preventDefault();
        active = (active + 1) % items.length;
        chosen = true;
        break;
      case "ArrowUp":
        e.preventDefault();
        active = (active - 1 + items.length) % items.length;
        chosen = true;
        break;
      case "Enter":
      case "Tab": {
        // An address written out in full is meant, not one that has it inside:
        // `colin@x.com` for `lin@x.com`.
        const typed = split().tail.trim().toLowerCase();
        const whole = /^[^\s@<>]+@[^\s@<>]+\.[^\s@<>.]{2,}$/.test(typed);
        if (whole && !chosen && items[active].addr.toLowerCase() !== typed) {
          open = false;
          if (e.key === "Enter") e.preventDefault();
          break;
        }
        e.preventDefault();
        if (askedFor !== split().tail.trim()) {
          void pickFirst(split().tail.trim());
          break;
        }
        pick(items[active]);
        break;
      }
      case "Escape":
        e.stopPropagation();
        open = false;
        break;
    }
  }
</script>

<div class="wrap">
  <textarea
    bind:this={inputEl}
    bind:value
    oninput={onInput}
    onkeydown={onKeydown}
    onblur={() => setTimeout(() => (open = false), 120)}
    rows="1"
    spellcheck="false"
    autocomplete="off"
  ></textarea>
  {#if open}
    <div class="suggest">
      {#each items as s, i (`${i} ${s.addr}`)}
        <button
          class="item"
          class:active={i === active}
          onmousedown={(e) => {
            e.preventDefault();
            pick(s);
          }}
        >
          <span class="name">{s.name || s.addr}</span>
          {#if s.name}<span class="addr">{s.addr}</span>{/if}
          {#if s.detail}<span class="addr detail">{s.detail}</span>{/if}
        </button>
      {/each}
    </div>
  {/if}
</div>

<style>
  .wrap {
    flex: 1;
    position: relative;
    min-width: 0;
  }
  textarea {
    display: block;
    width: 100%;
    font: inherit;
    font-size: 13.5px;
    line-height: 1.45;
    color: inherit;
    background: none;
    border: none;
    outline: none;
    padding: 0;
    resize: none;
    user-select: text;
    /* Grows with the list; past four lines it scrolls instead of pushing the
       message body off the window. */
    field-sizing: content;
    max-height: calc(4 * 1.45em);
    overflow-y: auto;
    overflow-wrap: anywhere;
  }
  .suggest {
    position: absolute;
    top: calc(100% + 6px);
    left: -8px;
    right: 0;
    max-width: 460px;
    background: var(--surface-raised);
    border: 1px solid var(--hairline-strong);
    border-radius: var(--radius-m);
    box-shadow: var(--shadow-pop);
    padding: 4px;
    z-index: 50;
    overflow: hidden;
  }
  .item {
    display: flex;
    align-items: baseline;
    gap: 10px;
    width: 100%;
    text-align: left;
    padding: 7px 10px;
    border-radius: var(--radius-s);
    font-size: 13px;
    min-width: 0;
  }
  .item.active,
  .item:hover {
    background: var(--hover);
  }
  .name {
    font-weight: 600;
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .addr {
    color: var(--text-faint);
    font-size: 12px;
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
    flex-shrink: 1;
  }
  .detail {
    margin-left: auto;
    flex-shrink: 2;
  }
</style>
