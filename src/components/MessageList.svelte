<script lang="ts">
  import { untrack } from "svelte";
  import { SvelteMap, SvelteSet } from "svelte/reactivity";
  import { api, type ListFilter, type ListSort } from "../lib/api";
  import type { MessageMeta, ThreadRow } from "../lib/types";
  import { folderLabel } from "../lib/folders";
  import { dayOf } from "../lib/dates";
  import { groupOf } from "../lib/listGroups";
  import { getLocale, t } from "../lib/i18n/index.svelte";
  import { ai } from "../lib/stores/ai.svelte";
  import { aiSessions } from "../lib/stores/aiSession.svelte";
  import { mail, rowKey } from "../lib/stores/mail.svelte";
  import { ui } from "../lib/stores/ui.svelte";
  import MessageRow from "./MessageRow.svelte";
  import SelectionBar from "./SelectionBar.svelte";
  import shibaEmpty from "../assets/shiba/empty.svg";
  import shibaError from "../assets/shiba/error.svg";
  import shibaFetching from "../assets/shiba/fetching.svg";
  import shibaFetchingStill from "../assets/shiba/fetching-still.svg";

  const title = $derived.by(() => {
    const f = mail.selectedFolder;
    return f ? folderLabel(f) : t("nav.inbox");
  });

  const unread = $derived(mail.selectedFolder?.unreadCount ?? 0);

  // Only the user's own folders can be renamed or deleted — provider folders
  // (Inbox, Trash, Spam…) are not ours to touch. Hidden in the unified view too:
  // a virtual folder stands for one real folder per account, and renaming all of
  // them at once is not what anyone means by "rename this".
  const editableFolder = $derived(
    !mail.unified && mail.selectedFolder?.role === null ? mail.selectedFolder : null,
  );

  function openEditor() {
    const f = editableFolder;
    if (f) ui.openFolderEditor({ id: f.id, name: f.displayName });
  }

  // AI Recap is an inbox catch-up: only there, only with unread mail.
  const recapAvailable = $derived(
    mail.selectedFolder?.role === "inbox" && unread > 0 && ai.keyPresent,
  );

  function openRecap() {
    // This folder's digest is already open in a window of its own — show it
    // there rather than scanning the same mail a second time.
    const detached = aiSessions.recapFor(mail.selectedFolderId);
    if (detached?.detached) {
      void aiSessions.detach(detached);
      return;
    }
    // The digest occupies the reading pane — clear the selection.
    mail.selectedThreadId = null;
    ui.openRecap();
  }

  let rowsEl: HTMLDivElement | undefined = $state();

  // Windowed rendering: only the rows near the viewport get live components,
  // so a folder with thousands of messages doesn't hold thousands of DOM
  // nodes. Rows are fixed-height (three nowrap lines) and so are the group
  // headings between them (fork addition), which keeps the arithmetic exact;
  // the real row height is measured off the first rendered row.
  const OVERSCAN = 8;
  const HEAD_H = 30;
  /** A message listed under an expanded conversation: two lines. */
  const CHILD_H = 50;
  let scrollTop = $state(0);
  let viewH = $state(0);
  let rowH = $state(76);

  type Item =
    | { kind: "head"; key: string; label: string }
    | { kind: "row"; key: string; thread: (typeof mail.threads)[number] }
    | { kind: "child"; key: string; thread: ThreadRow; msg: MessageMeta };

  // ---- expanded conversations (fork addition) -----------------------------
  // Outlook-style: a conversation's arrow lists its messages under it, newest
  // first. Their rows come from the same read the reading pane uses, fetched
  // when a conversation is opened out and again when the conversation changes.
  const expanded = new SvelteSet<number>();
  const children = new SvelteMap<number, { stamp: string; msgs: MessageMeta[] }>();
  const stampOf = (thread: ThreadRow) => `${thread.messageCount}:${thread.date}`;
  const canExpand = (thread: ThreadRow) =>
    mail.groupThreads && thread.messageId == null && thread.messageCount > 1;

  async function loadChildren(thread: ThreadRow) {
    const stamp = stampOf(thread);
    if (children.get(thread.id)?.stamp === stamp) return;
    try {
      const detail = await api.getThread(thread.id, null, mail.selectedFolderId);
      const msgs = [...detail.messages].sort((a, b) => b.date - a.date || b.id - a.id);
      children.set(thread.id, { stamp, msgs });
    } catch {
      expanded.delete(thread.id); // the conversation is gone
    }
  }

  function toggleExpand(thread: ThreadRow) {
    if (expanded.has(thread.id)) {
      expanded.delete(thread.id);
      return;
    }
    expanded.add(thread.id);
    void loadChildren(thread);
  }

  // New mail in an open conversation: refresh its messages.
  $effect(() => {
    for (const thread of mail.threads) {
      if (expanded.has(thread.id) && children.get(thread.id)?.stamp !== stampOf(thread)) {
        void loadChildren(thread);
      }
    }
  });
  // Another folder, or grouping off: start collapsed.
  $effect(() => {
    void mail.selectedFolderId;
    void mail.groupThreads;
    untrack(() => {
      expanded.clear();
      children.clear();
    });
  });

  /** Where a listed message lives, when that is not the folder on screen. */
  function elsewhere(msg: MessageMeta): string | null {
    if (mail.unified || msg.folderId === mail.selectedFolderId) return null;
    const f = mail.folders.find((x) => x.id === msg.folderId);
    return f ? folderLabel(f) : null;
  }

  function childDate(unix: number): string {
    const d = new Date(unix * 1000);
    const now = new Date();
    return d.toDateString() === now.toDateString()
      ? d.toLocaleTimeString(getLocale(), { hour: "numeric", minute: "2-digit" })
      : dayOf(unix);
  }

  // Rows with a heading wherever the group changes. Recomputed against the
  // clock of the moment the rows came in: "today" means today.
  const items = $derived.by<Item[]>(() => {
    const out: Item[] = [];
    const now = new Date();
    let last: string | null = null;
    for (const thread of mail.threads) {
      const g = groupOf(thread, mail.listSort, now);
      if (g.key !== last) {
        out.push({ kind: "head", key: `h:${g.key}:${out.length}`, label: g.label });
        last = g.key;
      }
      out.push({ kind: "row", key: `r:${thread.messageId ?? thread.id}`, thread });
      if (canExpand(thread) && expanded.has(thread.id)) {
        for (const msg of children.get(thread.id)?.msgs ?? []) {
          out.push({ kind: "child", key: `c:${thread.id}:${msg.id}`, thread, msg });
        }
      }
    }
    return out;
  });

  // Top of each item, and the total height at the end.
  const tops = $derived.by(() => {
    const out = new Array<number>(items.length + 1);
    let y = 0;
    for (let i = 0; i < items.length; i++) {
      out[i] = y;
      const kind = items[i].kind;
      y += kind === "head" ? HEAD_H : kind === "child" ? CHILD_H : rowH;
    }
    out[items.length] = y;
    return out;
  });

  /** The first item whose bottom is below `y`. */
  function itemAt(y: number): number {
    let lo = 0;
    let hi = items.length;
    while (lo < hi) {
      const mid = (lo + hi) >> 1;
      if (tops[mid + 1] <= y) lo = mid + 1;
      else hi = mid;
    }
    return lo;
  }

  const start = $derived(Math.max(0, itemAt(scrollTop) - OVERSCAN));
  const end = $derived(Math.min(items.length, itemAt(scrollTop + viewH) + 1 + OVERSCAN));
  const visible = $derived(items.slice(start, end));

  // ---- sort order (fork addition) ----------------------------------------
  const SORTS: ListSort[] = ["newest", "oldest", "sender"];
  let sortOpen = $state(false);

  function chooseSort(sort: ListSort) {
    sortOpen = false;
    void mail.setListSort(sort);
  }

  // ---- show only… (fork addition) — the second half of the same menu ------
  const FILTERS: ListFilter[] = ["all", "unread", "attachments", "starred"];

  function chooseFilter(filter: ListFilter) {
    sortOpen = false;
    void mail.setListFilter(filter);
  }

  // Measure the row height for the windowing arithmetic. Rows are NOT perfectly
  // uniform — one with an empty snippet is a line shorter — so as different rows
  // scroll into the measured slot, a two-way `!= rowH` update would flip rowH
  // between e.g. 68 and 76 forever: that feeds `visible`, which re-runs this
  // effect, which re-measures… Svelte caps that as `effect_update_depth_exceeded`
  // and then stops applying updates — the whole UI freezes (list stops loading,
  // clicks stop opening) until a full restart. So only ever ratchet *up* to the
  // tallest row seen; it converges in a couple of steps and can't oscillate.
  // Overestimating a little is harmless — overscan keeps the viewport full.
  $effect(() => {
    void visible;
    const el = rowsEl?.querySelector<HTMLElement>("button.row");
    if (el && el.offsetHeight > rowH) rowH = el.offsetHeight;
  });

  // A new folder (or grouping mode, or order) is a new list — start it at the top.
  $effect(() => {
    void mail.selectedFolderId;
    void mail.groupThreads;
    void mail.listSort;
    if (rowsEl) rowsEl.scrollTop = 0;
    scrollTop = 0;
  });

  // The keys move through the list: what they come to is to be seen. A click
  // is on a row that is, and a list that is read again stays where it is.
  $effect(() => {
    const threadId = mail.selectedThreadId;
    const messageId = mail.selectedMessageId;
    if (threadId === null) return;
    untrack(() => {
      const i = items.findIndex(
        (item) =>
          item.kind === "row" &&
          item.thread.id === threadId &&
          (mail.groupThreads || item.thread.messageId === messageId),
      );
      if (i < 0 || !rowsEl) return;
      // A message picked out of a conversation is not the row above it.
      if (mail.groupThreads && messageId !== null) return;
      const [top, bottom] = [tops[i], tops[i + 1]];
      if (top < rowsEl.scrollTop) rowsEl.scrollTop = Math.max(0, top - HEAD_H);
      else if (bottom > rowsEl.scrollTop + rowsEl.clientHeight) {
        // A little further: rows are a fraction higher than they measure.
        rowsEl.scrollTop = bottom - rowsEl.clientHeight + 8;
      }
    });
  });

  // ---- emptying the trash (fork addition) ---------------------------------
  // Said twice: what goes from there is gone for good.
  const trash = $derived(
    !mail.unified && mail.selectedFolder?.role === "trash" && mail.threads.length > 0 && mail.listFilter === "all"
      ? mail.selectedFolder
      : null,
  );
  let emptying = $state<{ folderId: number; count: number } | null>(null);
  async function emptyTrash() {
    const folder = trash;
    if (!folder) return;
    if (emptying?.folderId !== folder.id) {
      const count = await api.trashCount(folder.id).catch(() => 0);
      if (count === null) mail.noteError(t("list.empty_trash_wait"));
      else if (count > 0) emptying = { folderId: folder.id, count };
      return;
    }
    emptying = null;
    mail.removeRowsFromList(mail.threads.map(rowKey));
    await api.emptyTrash(folder.id).catch(() => mail.noteError(t("ops.delete_failed")));
  }

  function onScroll() {
    if (!rowsEl) return;
    scrollTop = rowsEl.scrollTop;
    if (rowsEl.scrollTop + rowsEl.clientHeight > rowsEl.scrollHeight - 400) {
      if (mail.threads.length >= 100) void mail.loadMoreThreads();
    }
  }
</script>

<svelte:window
  onkeydown={(e) => {
    if (sortOpen && e.key === "Escape") {
      sortOpen = false;
      e.stopPropagation();
    }
  }}
/>

<section class="list">
  <header class="head">
    {#if mail.selecting}
      <!-- The header becomes the action bar rather than a second strip
           appearing: same height, no rows covered, no chrome when idle. -->
      <SelectionBar />
    {:else}
      <h1>{title}</h1>
      {#if editableFolder}
        <button class="edit" onclick={openEditor} title={t("folder.edit")} aria-label={t("folder.edit")}>
          <svg width="13" height="13" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.3" stroke-linejoin="round">
            <path d="M11.2 2.6l2.2 2.2M9.9 3.9l2.2 2.2-6.4 6.4-2.9.7.7-2.9 6.4-6.4z" />
          </svg>
        </button>
      {/if}
      <div class="head-right">
        {#if trash}
          <button
            class="empty-trash microlabel"
            class:sure={emptying?.folderId === trash.id}
            onclick={() => void emptyTrash()}
            onblur={() => (emptying = null)}
          >
            {emptying?.folderId === trash.id ? t("list.empty_trash_sure", { n: emptying.count }) : t("list.empty_trash")}
          </button>
        {/if}
        {#if recapAvailable}
          <button class="recap-chip" onclick={openRecap}>✦ {t("ai.recap")}</button>
        {/if}
        {#if unread > 0 && mail.canMarkFolderRead}
          <!-- The count is also the way to clear it: it is only there when
               there is something to mark. -->
          <button
            class="unread-btn microlabel"
            onclick={() => void mail.markFolderRead()}
            title={t("list.mark_all_read_hint")}
          >
            <span class="count-text">{t("list.unread", { n: unread })}</span>
            <span class="clear-text">{t("list.mark_all_read")}</span>
          </button>
        {/if}
        <div class="sort">
          <button
            class="sort-btn"
            class:open={sortOpen}
            class:filtered={mail.listFilter !== "all"}
            onclick={() => (sortOpen = !sortOpen)}
            title={t("list.sort")}
            aria-label={t("list.sort")}
            aria-expanded={sortOpen}
          >
            <svg width="13" height="13" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.3" stroke-linecap="round">
              <path d="M2.5 4h11M4.5 8h7M6.5 12h3" />
            </svg>
          </button>
          {#if sortOpen}
            <!-- svelte-ignore a11y_no_static_element_interactions -->
            <div class="sort-scrim" onclick={() => (sortOpen = false)} onkeydown={() => {}}></div>
            <div class="sort-menu" role="menu">
              <div class="menu-label">{t("list.sort_label")}</div>
              {#each SORTS as sort (sort)}
                <button
                  role="menuitemradio"
                  aria-checked={mail.listSort === sort}
                  class:active={mail.listSort === sort}
                  onclick={() => chooseSort(sort)}
                >
                  <span class="tick">{mail.listSort === sort ? "✓" : ""}</span>
                  {t(`list.sort_${sort}`)}
                </button>
              {/each}
              <div class="menu-rule"></div>
              <div class="menu-label">{t("list.filter")}</div>
              {#each FILTERS as filter (filter)}
                <button
                  role="menuitemradio"
                  aria-checked={mail.listFilter === filter}
                  class:active={mail.listFilter === filter}
                  onclick={() => chooseFilter(filter)}
                >
                  <span class="tick">{mail.listFilter === filter ? "✓" : ""}</span>
                  {t(`list.filter_${filter}`)}
                </button>
              {/each}
            </div>
          {/if}
        </div>
        {#if mail.threads.length > 0}
          <span class="nav-hint" title="{t('shortcuts.next')} · {t('shortcuts.prev')}">
            <svg width="11" height="11" viewBox="0 0 12 12" fill="none" stroke="currentColor" stroke-width="1.3">
              <path d="M3.5 5L6 2.5 8.5 5" />
              <path d="M3.5 7L6 9.5 8.5 7" />
            </svg>
            <kbd>J</kbd><kbd>K</kbd>
          </span>
        {/if}
      </div>
    {/if}
  </header>
  {#if mail.listFilter !== "all"}
    <!-- Said in so many words, with the way back beside it: a filter nobody
         remembers turning on is mail that looks lost. -->
    <div class="filter-bar">
      <span>{t("list.filter_showing", { what: t(`list.filter_${mail.listFilter}`) })}</span>
      <button onclick={() => void mail.setListFilter("all")}>{t("list.filter_clear")}</button>
    </div>
  {/if}
  <div
    class="rows"
    class:selecting={mail.selecting}
    bind:this={rowsEl}
    bind:clientHeight={viewH}
    onscroll={onScroll}
  >
    {#if mail.threads.length === 0 && !mail.threadsLoading}
      <div class="empty">
        {#if mail.loadFailed}
          <img class="mascot" src={shibaError} alt="" />
          <button class="retry" onclick={() => void mail.retryLoad()}>{t("list.load_failed")}</button>
        {:else}
          {#if mail.syncState === "syncing"}
            <picture>
              <source media="(prefers-reduced-motion: reduce)" srcset={shibaFetchingStill} />
              <img class="mascot" src={shibaFetching} alt="" />
            </picture>
          {:else}
            <img class="mascot" src={shibaEmpty} alt="" />
          {/if}
          {mail.syncState === "syncing"
            ? t("sync.syncing")
            : mail.listFilter !== "all"
              ? t("list.filter_empty")
              : t("list.empty")}
        {/if}
      </div>
    {:else}
      <div class="spacer" style="height: {tops[start]}px"></div>
      {#each visible as item (item.key)}
        {#if item.kind === "head"}
          <div class="group-head" style="height: {HEAD_H}px">{item.label}</div>
        {:else if item.kind === "child"}
          {@const msg = item.msg}
          {@const where = elsewhere(msg)}
          <button
            class="child"
            class:unread={!msg.isRead}
            class:selected={mail.selectedMessageId === msg.id}
            style="height: {CHILD_H}px"
            onclick={() => {
              mail.selectedThreadId = item.thread.id;
              mail.selectedMessageId = msg.id;
            }}
            ondblclick={() => {
              const folder = mail.selectedFolderId;
              if (folder !== null) void api.openMessageWindow(folder, item.thread.id, msg.id);
            }}
          >
            <span class="child-line1">
              <bdi class="child-from">{msg.from.name || msg.from.addr}</bdi>
              {#if where}<span class="child-where">{where}</span>{/if}
              {#if msg.hasAttachments}<span class="child-clip" aria-hidden="true">📎</span>{/if}
              <span class="child-date">{childDate(msg.date)}</span>
            </span>
            <span class="child-snippet"><bdi>{msg.snippet}</bdi></span>
          </button>
        {:else}
        {@const thread = item.thread}
        <MessageRow
          {thread}
          expanded={canExpand(thread) ? expanded.has(thread.id) : null}
          onexpand={() => toggleExpand(thread)}
          selected={mail.groupThreads
            ? mail.selectedThreadId === thread.id
            : mail.selectedMessageId === thread.messageId}
          checked={mail.isSelected(rowKey(thread))}
          onselect={() => {
            mail.selectedThreadId = thread.id;
            mail.selectedMessageId = thread.messageId ?? null;
          }}
          ontoggle={(extend) => mail.toggleRow(rowKey(thread), extend)}
          onopen={() => {
            const folder = mail.selectedFolderId;
            if (folder !== null) {
              void api.openMessageWindow(folder, thread.id, mail.groupThreads ? null : (thread.messageId ?? null));
            }
          }}
        />
        {/if}
      {/each}
      <div class="spacer" style="height: {tops[items.length] - tops[end]}px"></div>
    {/if}
  </div>
</section>

<style>
  /* One message of an expanded conversation, set in under its row. */
  .child {
    display: flex;
    flex-direction: column;
    justify-content: center;
    gap: 2px;
    width: 100%;
    padding: 0 16px 0 34px;
    text-align: left;
    border-bottom: 1px solid var(--hairline);
    background: var(--surface);
  }
  .child:hover {
    background: var(--hover);
  }
  .child.selected {
    background: var(--selected);
  }
  .child-line1 {
    display: flex;
    align-items: baseline;
    gap: 8px;
    min-width: 0;
    padding-right: 21px;
  }
  .child-from {
    font-size: 13px;
    color: var(--text-dim);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    min-width: 0;
  }
  .child.unread .child-from {
    color: var(--text);
    font-weight: 700;
  }
  .child-where {
    font-size: 10.5px;
    color: var(--text-faint);
    border: 1px solid var(--hairline-strong);
    border-radius: 3px;
    padding: 0 4px;
    flex-shrink: 0;
  }
  .empty-trash {
    color: var(--text-dim);
    white-space: nowrap;
  }
  .empty-trash:hover {
    color: var(--text);
  }
  .empty-trash.sure {
    color: var(--danger);
  }
  .child-clip {
    font-size: 10px;
    flex-shrink: 0;
  }
  .child-date {
    margin-left: auto;
    font-family: var(--font-mono);
    font-size: 10.5px;
    color: var(--text-faint);
    flex-shrink: 0;
  }
  .child-snippet {
    font-size: 12px;
    color: var(--text-faint);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .group-head {
    display: flex;
    align-items: flex-end;
    padding: 0 16px 5px;
    box-sizing: border-box;
    font-size: 11.5px;
    font-weight: 600;
    color: var(--text-faint);
    border-bottom: 1px solid var(--hairline);
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .sort {
    position: relative;
    display: flex;
  }
  .sort-btn {
    display: flex;
    align-items: center;
    justify-content: center;
    width: 22px;
    height: 22px;
    border-radius: var(--radius-s);
    color: var(--text-faint);
  }
  .sort-btn:hover,
  .sort-btn.open {
    color: var(--text);
    background: var(--hover);
  }
  .sort-scrim {
    position: fixed;
    inset: 0;
    z-index: 40;
  }
  .sort-menu {
    position: absolute;
    top: calc(100% + 6px);
    right: 0;
    z-index: 41;
    min-width: 150px;
    padding: 4px;
    background: var(--surface-raised);
    border: 1px solid var(--hairline-strong);
    border-radius: var(--radius-m);
    box-shadow: var(--shadow-pop);
    display: flex;
    flex-direction: column;
  }
  .sort-menu button {
    display: flex;
    align-items: center;
    gap: 6px;
    padding: 6px 10px 6px 6px;
    border-radius: var(--radius-s);
    font-size: 13px;
    text-align: left;
    white-space: nowrap;
  }
  .sort-menu button:hover {
    background: var(--hover);
  }
  .sort-menu .menu-label {
    padding: 6px 10px 2px 8px;
    font-size: 11px;
    color: var(--text-faint);
  }
  .sort-menu .menu-rule {
    height: 1px;
    margin: 4px 6px;
    background: var(--hairline);
  }
  .sort-btn.filtered {
    color: var(--text);
    background: var(--hover);
  }
  .filter-bar {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    padding: 6px 16px;
    font-size: 12px;
    color: var(--text-dim);
    background: var(--hover);
    border-top: 1px solid var(--hairline);
    border-bottom: 1px solid var(--hairline);
  }
  .filter-bar button {
    padding: 2px 8px;
    border: 1px solid var(--hairline-strong);
    border-radius: var(--radius-s);
    color: var(--text);
    font-size: 12px;
    white-space: nowrap;
  }
  .filter-bar button:hover {
    background: var(--bg);
  }
  .sort-menu .tick {
    width: 14px;
    text-align: center;
    color: var(--text-faint);
  }
  .sort-menu button.active {
    font-weight: 600;
  }
  /* Reads as the plain count; under the pointer it says what a click does. */
  .unread-btn {
    color: inherit;
    padding: 2px 6px;
    margin: -2px -6px;
    border-radius: var(--radius-s);
  }
  .unread-btn .clear-text {
    display: none;
  }
  .unread-btn:hover,
  .unread-btn:focus-visible {
    color: var(--text);
    background: var(--hover);
  }
  .unread-btn:hover .count-text,
  .unread-btn:focus-visible .count-text {
    display: none;
  }
  .unread-btn:hover .clear-text,
  .unread-btn:focus-visible .clear-text {
    display: inline;
  }
  .list {
    width: var(--list-w);
    flex-shrink: 0;
    display: flex;
    flex-direction: column;
    border-right: 1px solid var(--hairline);
    background: var(--bg);
    min-width: 0;
  }
  .head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    padding: 18px 16px 12px;
    /* Pinned so the strip's contents can change without moving the list under
       the pointer — the selection bar replaces the title, and the AI Recap chip
       comes and goes with the unread count. */
    min-height: 57px;
  }
  .head-right {
    display: flex;
    align-items: center;
    gap: 10px;
    min-width: 0;
  }
  /* Sits right after the folder name, quiet until the header is hovered —
     it is a rare action and shouldn't compete with the title. */
  .edit {
    display: flex;
    align-items: center;
    justify-content: center;
    width: 22px;
    height: 22px;
    margin-right: auto;
    border-radius: var(--radius-s);
    color: var(--text-faint);
    opacity: 0;
    transition: opacity 0.12s ease;
  }
  .head:hover .edit,
  .edit:focus-visible {
    opacity: 1;
  }
  .edit:hover {
    background: var(--hover);
    color: var(--text);
  }
  @media (prefers-reduced-motion: reduce) {
    .edit {
      transition: none;
    }
  }
  .nav-hint {
    display: inline-flex;
    align-items: center;
    gap: 3px;
    color: var(--text-faint);
    flex-shrink: 0;
  }
  .nav-hint kbd {
    font-family: var(--font-mono);
    font-size: 10px;
    color: var(--text-faint);
  }
  /* Violet — an AI moment */
  .recap-chip {
    padding: 4px 11px;
    border-radius: 999px;
    border: 1px solid var(--accent-dim);
    color: var(--accent);
    font-size: 12px;
    font-weight: 600;
    white-space: nowrap;
  }
  .recap-chip:hover {
    background: var(--accent-soft);
  }
  /* Quiet-zine character moment: the chip sits slightly askew, like a stamp. */
  :global(:root[data-theme="warm-light"]) .recap-chip,
  :global(:root[data-theme="warm-dark"]) .recap-chip {
    border-radius: 3px;
    background: var(--surface);
    transform: rotate(-1.5deg);
  }
  @media (prefers-reduced-motion: reduce) {
    :global(:root[data-theme="warm-light"]) .recap-chip,
    :global(:root[data-theme="warm-dark"]) .recap-chip {
      transform: none;
    }
  }
  h1 {
    font-size: 17px;
    font-weight: 800;
    letter-spacing: -0.02em;
  }
  .rows {
    overflow-y: auto;
    flex: 1;
  }
  .empty {
    padding: 48px 16px;
    text-align: center;
    color: var(--text-faint);
    font-size: 13px;
  }
  .mascot {
    display: block;
    width: 96px;
    height: 96px;
    margin: 0 auto 12px;
  }
  /* Reads as the same line of text the empty state shows, only clickable —
     the failure is the message, the retry is not a separate control. */
  .retry {
    font: inherit;
    color: inherit;
    background: none;
    border: none;
    padding: 0;
    cursor: pointer;
    text-decoration: underline;
    text-underline-offset: 3px;
  }
  .retry:hover {
    color: var(--text-dim);
  }
</style>
