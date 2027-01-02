// Mail data store: the frontend's mirror of the Rust cache. Refreshed on
// backend events, mutated optimistically by UI actions later.
import { listen } from "@tauri-apps/api/event";
import { api, setTrashInView, errorCode, reportError, type ListFilter, type ListSort, type UnsentDraft, type WaitingSends } from "../api";
import { t } from "../i18n/index.svelte";
import type { Account, Folder, SyncReason, SyncState, ThreadRow } from "../types";

const PAGE = 100;

/** Sentinel "account id" meaning every mailbox at once — the unified view.
 *  Persisted in the `active_account` setting like a real id. */
export const UNIFIED = "*";

const state = $state({
  booted: false,
  accounts: [] as Account[],
  activeAccountId: null as string | null,
  folders: [] as Folder[],
  threads: [] as ThreadRow[],
  selectedFolderId: null as number | null,
  selectedThreadId: null as number | null,
  selectedMessageId: null as number | null,
  /** The role of the folder a message window was opened from: it has no list
   *  of folders to look it up in. */
  windowRole: null as string | null,
  opened: [] as { id: number; isStarred: boolean; isRead: boolean }[],
  groupThreads: true,
  listSort: "newest" as ListSort,
  // What the list is narrowed to (fork addition). Never remembered: a filter
  // left on is mail that looks missing, so every folder opens showing all.
  listFilter: "all" as ListFilter,
  syncState: "idle" as SyncState,
  syncMessage: null as string | null,
  /** What is wrong, and with which mailbox. */
  syncTrouble: null as { accountId: string; reason: SyncReason } | null,
  syncProgress: null as { done: number; total: number } | null,
  // When the mailbox in view last finished a pass (ms), for the "checked at"
  // line under the folders. Null until one finishes in this session.
  lastChecked: null as number | null,
  // The user asked for a send/receive and no engine has answered yet: the
  // indicator shows the mascot at once instead of waiting for the engine.
  syncRequested: false,
  threadsLoading: false,
  // How many rows have been FETCHED for the current folder — the paging offset.
  // Deliberately not `threads.length`: an optimistic archive/delete shrinks the
  // list, and paging from that shorter length skips exactly as many server rows
  // as were removed. One row per action went unnoticed; bulk removes dozens.
  fetched: 0,
  // Rows ticked for a bulk action, by `rowKey`. Empty means "no selection" and
  // the list shows no selection chrome at all.
  selectedKeys: [] as number[],
  // Where the last tick happened, so Shift+click can extend a range from it.
  anchorKey: null as number | null,
  // Transient notice for a queued op that failed after all retries.
  opError: null as string | null,
  // A send still held back, so it can be undone (fork addition): seconds left
  // tick down to zero, then the offer goes.
  heldSend: null as { opId: number; draftId: number; left: number } | null,
  /** Mail just archived, deleted or moved, while it can be had back. */
  filed: null as { id: number; kind: FilingKind; count: number; left: number } | null,
  /** Letters that could not be sent (fork addition). Kept in the database, so
   *  they are still here after a restart. */
  unsent: [] as UnsentDraft[],
  /** Letters still trying to go out after ten minutes. */
  waitingSends: { count: 0, op: null, reason: null } as WaitingSends,
  // The last attempt to read folders or mail out of the cache failed. Without
  // this an empty list is ambiguous, and the app answers "nothing to skim" to
  // a mailbox full of mail — the one thing it must never do.
  loadFailed: false,
});

/** Membership lookup for the selection. Rebuilt only when the selection
 *  changes, so the per-row check while rendering stays O(1). */
const selectedSet = $derived(new Set(state.selectedKeys));

/** The canonical identity of a list row. Rows are threads when grouping is on
 *  and messages when it is off, so this is the one expression that identifies a
 *  row in either mode — used for `{#each}` keys, paging dedupe and selection.
 *  The two id spaces can collide numerically, which is safe only because the
 *  selection is cleared whenever the grouping mode changes. */
export type Highlighted = { threadId: number; messageId: number | null };

export function rowKey(t: ThreadRow): number {
  return t.messageId ?? t.id;
}

let listenersAttached = false;
/** A refresh arrived before there was an account (or a folder) to refresh. The
 *  engines start syncing in Rust's `setup`, so their first `folders:updated`
 *  routinely beats the webview's own boot queries; dropping it used to cost the
 *  user a full poll interval of staring at an empty list. */
let missedRefresh = false;
let opErrorTimer: ReturnType<typeof setTimeout> | null = null;
let heldTimer: ReturnType<typeof setInterval> | null = null;

function clearHeld() {
  state.heldSend = null;
  if (heldTimer) clearInterval(heldTimer);
  heldTimer = null;
}
// Last reported engine state per account — the unified view's indicator
// aggregates these instead of following one mailbox.
export type FilingKind = "archive" | "delete" | "junk" | "move";
let filedTimer: ReturnType<typeof setInterval> | null = null;
function clearFiled() {
  if (filedTimer) clearInterval(filedTimer);
  filedTimer = null;
  state.filed = null;
}

type SyncStatus = { state: SyncState; message: string | null; reason: SyncReason | null };
const syncByAccount = new Map<string, SyncStatus>();

function troubleOf(accountId: string | null, s: SyncStatus | undefined) {
  return accountId && s?.state === "error" ? { accountId, reason: s.reason ?? "other" } : null;
}
// When each engine last finished a pass, so switching mailboxes shows its own time.
const checkedByAccount = new Map<string, number>();
let syncRequestTimer: ReturnType<typeof setTimeout> | null = null;

function endSyncRequest() {
  state.syncRequested = false;
  if (syncRequestTimer) clearTimeout(syncRequestTimer);
  syncRequestTimer = null;
}

/** The "checked at" time for what is in view: the newest of every mailbox in
 *  the unified view, else the active one's. */
function applyLastChecked() {
  if (isUnified()) {
    const times = [...checkedByAccount.values()];
    state.lastChecked = times.length > 0 ? Math.max(...times) : null;
  } else {
    state.lastChecked = state.activeAccountId
      ? (checkedByAccount.get(state.activeAccountId) ?? null)
      : null;
  }
}

function isUnified(): boolean {
  return state.activeAccountId === UNIFIED && state.accounts.length > 1;
}

/** One indicator over every engine: busy wins, then trouble, then quiet. */
function applyAggregateSyncState() {
  const states = [...syncByAccount.entries()];
  const first = (wanted: SyncState) => states.find(([, s]) => s.state === wanted);
  const [id, pick] = first("syncing") ?? first("error") ?? first("offline") ?? [null, undefined];
  state.syncTrouble = troubleOf(id, pick);
  state.syncState = pick?.state ?? "idle";
  state.syncMessage = pick?.message ?? null;
  if (state.syncState !== "syncing") state.syncProgress = null;
}

/** Show a failure notice (a queued op gave up after retries). It clears itself,
 *  unless it is one the user must not miss: then a click takes it away. */
function showOpError(message: string, stays = false) {
  state.opError = message;
  if (opErrorTimer) clearTimeout(opErrorTimer);
  opErrorTimer = null;
  if (stays) return;
  opErrorTimer = setTimeout(() => {
    state.opError = null;
    opErrorTimer = null;
  }, 6000);
}

async function refreshUnsent() {
  state.unsent = await api.unsentDrafts().catch(() => state.unsent);
  void refreshWaiting();
}

async function refreshWaiting() {
  state.waitingSends = await api.waitingSends().catch(() => state.waitingSends);
}

async function attachListeners() {
  if (listenersAttached) return;
  listenersAttached = true;

  // Emitted whenever a draft is sent, thrown away or sent again.
  await listen("drafts:updated", () => void refreshUnsent());
  void refreshUnsent();

  await listen("folders:updated", () => void refreshFolders());
  // The sync engine can adopt a display name from the mailbox's own sent mail;
  // the settings screen and the From picker should show it without a restart.
  await listen("accounts:updated", () => void refreshAccounts());
  await listen<{ folderId?: number }>("mail:updated", (e) => {
    // The unified list can show any folder's mail, so every update may
    // concern it — one bounded page query, cheap enough to just refresh.
    if (!e.payload?.folderId || isUnified() || e.payload.folderId === state.selectedFolderId) {
      void refreshThreads();
    }
    void refreshFolders();
  });
  // Back from the tray. Hiding the window only hides the webview, so nothing
  // here re-runs on its own — and a view left empty by a failed read would
  // stay empty however many times the user reopened it. Cheap local queries,
  // so they run only when there is something to put right.
  await listen("window:shown", () => {
    if (state.loadFailed || state.threads.length === 0) void retryLoad();
  });
  // Toast body click: jump to the message's thread.
  await listen<{ folderId: number; threadId: number; messageId: number }>(
    "mail:open-thread",
    (e) => void openLocation(e.payload.folderId, e.payload.threadId, e.payload.messageId),
  );
  // Every account's engine reports here — only the active one drives the
  // sync indicator (so a background mailbox can't clobber it), except in the
  // unified view, where the indicator aggregates all of them.
  await listen<{ state: SyncState; message: string | null; reason?: SyncReason | null; accountId?: string }>(
    "sync:status",
    (e) => {
      // Nothing is reported while a letter just waits, so look when a round ends.
      if (e.payload.state !== "syncing") void refreshWaiting();
      if (e.payload.accountId) {
        syncByAccount.set(e.payload.accountId, {
          state: e.payload.state,
          message: e.payload.message ?? null,
          reason: e.payload.reason ?? null,
        });
        if (e.payload.state === "idle") checkedByAccount.set(e.payload.accountId, Date.now());
      }
      if (isUnified()) {
        endSyncRequest();
        applyAggregateSyncState();
        applyLastChecked();
        return;
      }
      if (e.payload.accountId && e.payload.accountId !== state.activeAccountId) return;
      endSyncRequest();
      applyLastChecked();
      state.syncState = e.payload.state;
      state.syncMessage = e.payload.message ?? null;
      const id = e.payload.accountId ?? null;
      state.syncTrouble = troubleOf(id, id ? syncByAccount.get(id) : undefined);
      if (e.payload.state !== "syncing") state.syncProgress = null;
    },
  );
  await listen<{ folderId: number; done: number; total: number }>("sync:progress", (e) => {
    if (e.payload.folderId === state.selectedFolderId) {
      state.syncProgress = { done: e.payload.done, total: e.payload.total };
    }
  });
  // A send went into its hold (fork addition), from this window or a compose
  // window: offer Undo until the backend lets the engine have it. The last
  // second is not offered — by then the answer could only be "too late".
  await listen<{ opId: number; draftId: number; seconds: number }>("send:held", (e) => {
    clearHeld();
    state.heldSend = { opId: e.payload.opId, draftId: e.payload.draftId, left: e.payload.seconds - 1 };
    heldTimer = setInterval(() => {
      if (!state.heldSend || state.heldSend.left <= 1) clearHeld();
      else state.heldSend = { ...state.heldSend, left: state.heldSend.left - 1 };
    }, 1000);
  });
  // The same for mail that was filed, from this window or another: the last
  // one only, as with undo everywhere.
  await listen<{ id: number; kind: FilingKind; count: number; seconds: number }>("mail:filed", (e) => {
    clearFiled();
    const { id, kind, count, seconds } = e.payload;
    state.filed = { id, kind, count, left: seconds - 1 };
    filedTimer = setInterval(() => {
      if (!state.filed || state.filed.left <= 1) clearFiled();
      else state.filed = { ...state.filed, left: state.filed.left - 1 };
    }, 1000);
  });
  await listen<{ opId: number }>("send:undone", (e) => {
    if (state.heldSend?.opId === e.payload.opId) clearHeld();
  });
  // A queued mutation gave up after retries. Tell the user, and refresh so any
  // optimistic state the backend rolled back (e.g. a reverted RSVP) reappears.
  await listen<{ kind?: string; message?: string; subject?: string }>("ops:failed", (e) => {
    const kind = e.payload?.kind;
    // A letter is not a notice that clears itself: it stays offered in the
    // sidebar until it is sent, put in Drafts or thrown away.
    if (kind === "send" || kind === "save_draft") {
      void refreshUnsent();
      return;
    }
    const key =
      kind === "rsvp"
        ? "ops.rsvp_failed"
        : kind === "move"
          ? "ops.move_failed"
          : kind === "delete"
            ? "ops.delete_failed"
            : kind === "file_sent"
              ? "ops.sent_copy_failed"
              : "ops.failed";
    const subject = e.payload?.subject;
    showOpError(t(key) + (subject ? ` · ${subject}` : ""), kind === "file_sent");
    void refreshThreads();
    void refreshFolders();
  });
}

function activeAccount(): Account | null {
  return state.accounts.find((a) => a.id === state.activeAccountId) ?? null;
}

/** Every read of the cache the list depends on goes through here. A rejected
 *  query used to end as an unhandled rejection in `skim-frontend.log` while the
 *  UI quietly claimed the folder was empty; now it says so, and can be retried.
 *  Returns null when the read failed — the caller keeps what it had.
 *
 *  Only a page of rows arriving clears the flag again (`shown`), never a folder
 *  read: refreshes run in pairs, and a folder query that outlives its sibling's
 *  failure must not talk the list back into trusting itself. */
async function guard<T>(read: () => Promise<T>): Promise<T | null> {
  try {
    return await read();
  } catch (e) {
    state.loadFailed = true;
    reportError("mail.load", e);
    return null;
  }
}

/** The rows the list is about to render came out of the cache — whatever went
 *  wrong before, the view is honest again. */
function shown(rows: ThreadRow[]) {
  state.threads = rows;
  state.fetched = rows.length;
  state.loadFailed = false;
}

/** Read the folders and the current page again after a failed load. Local
 *  SQLite queries, so it costs nothing to offer and nothing to take. */
async function retryLoad() {
  await refreshFolders();
  await refreshThreads();
}

/** Re-read the account rows in place, keeping the current selection. */
async function refreshAccounts() {
  try {
    state.accounts = await api.listAccounts();
  } catch {
    // A failed refresh just leaves the rows we already have.
  }
}

async function refreshFolders() {
  const accountId = state.activeAccountId;
  if (accountId === null) {
    missedRefresh = true;
    return;
  }
  const folders = await guard(() =>
    accountId === UNIFIED ? api.listUnifiedFolders() : api.listFolders(accountId),
  );
  if (folders === null) return;
  // The user may have switched accounts mid-fetch — these folders belong to
  // the previous mailbox.
  if (state.activeAccountId !== accountId) return;
  state.folders = folders;
  // Auto-select inbox once it appears — also when the selected folder is gone
  // (e.g. a virtual label vanished with its last message).
  if (
    state.selectedFolderId === null ||
    !state.folders.some((f) => f.id === state.selectedFolderId)
  ) {
    const inbox = state.folders.find((f) => f.role === "inbox");
    if (inbox) await selectFolder(inbox.id);
  }
}

/** Make another mailbox the active one: reset the view, load its folders
 *  (auto-selecting the inbox), and remember the choice across restarts. */
async function switchAccount(id: string) {
  const valid =
    id === UNIFIED ? state.accounts.length > 1 : state.accounts.some((a) => a.id === id);
  if (id === state.activeAccountId || !valid) return;
  state.activeAccountId = id;
  state.selectedFolderId = null;
  state.selectedThreadId = null;
  state.selectedMessageId = null;
  state.folders = [];
  state.threads = [];
  state.fetched = 0;
  clearSelection();
  // What is wrong with it was said while another one was in view.
  const known = syncByAccount.get(id);
  state.syncState = known?.state === "error" ? "error" : "idle";
  state.syncMessage = known?.state === "error" ? known.message : null;
  state.syncTrouble = troubleOf(id, known);
  state.syncProgress = null;
  endSyncRequest();
  if (id === UNIFIED) applyAggregateSyncState();
  applyLastChecked();
  void api.setSetting("active_account", id);
  await refreshFolders();
}

/** Open a folder/thread/message wherever it lives — switching the active
 *  account first when the target belongs to another mailbox (toast clicks,
 *  cold-start pending opens, AI citations, search hits). */
async function openLocation(folderId: number, threadId: number | null, messageId: number) {
  if (isUnified()) {
    // The unified view has no real folders — map the target onto its virtual
    // counterpart (same role, or same label name).
    let ref: { role: string | null; displayName: string };
    try {
      ref = await api.folderRef(folderId);
    } catch {
      return; // the folder is gone (stale hit) — nothing to open
    }
    const target = state.folders.find((f) =>
      ref.role !== null
        ? f.role === ref.role
        : f.role === null && f.displayName.toLowerCase() === ref.displayName.toLowerCase(),
    );
    if (!target) return;
    if (target.id !== state.selectedFolderId) await selectFolder(target.id);
  } else {
    if (!state.folders.some((f) => f.id === folderId)) {
      let owner: string;
      try {
        owner = await api.folderAccountId(folderId);
      } catch {
        return; // the folder is gone (stale hit) — nothing to open
      }
      await switchAccount(owner);
    }
    if (folderId !== state.selectedFolderId) await selectFolder(folderId);
  }
  if (threadId === null) return;
  state.selectedThreadId = threadId;
  // Match a normal click: in flat mode the list highlights by message id, so
  // point it at the opened message; grouped mode highlights by thread and
  // wants a null message id to keep the conversation view.
  state.selectedMessageId = state.groupThreads ? null : messageId;
}

/** One page of rows for a folder — threads when grouping is on, else messages.
 *  Negative ids are virtual (cross-account) folders, addressed by role/label. */
function fetchPage(folderId: number, offset: number, limit = PAGE): Promise<ThreadRow[]> {
  if (folderId < 0) {
    const virtual = state.folders.find((f) => f.id === folderId);
    if (!virtual) return Promise.resolve([]);
    const label = virtual.role === null ? virtual.displayName : null;
    return state.groupThreads
      ? api.listUnifiedThreads(virtual.role, label, offset, limit, state.listSort, state.listFilter)
      : api.listUnifiedMessages(virtual.role, label, offset, limit, state.listSort, state.listFilter);
  }
  return state.groupThreads
    ? api.listThreads(folderId, offset, limit, state.listSort, state.listFilter)
    : api.listMessages(folderId, offset, limit, state.listSort, state.listFilter);
}

/** Deepest a refresh will re-read. A list scrolled thousands of rows down does
 *  not need all of them re-fetched every time a message arrives. */
const MAX_REFRESH = 2000;

async function refreshThreads() {
  const folderId = state.selectedFolderId;
  if (folderId === null) {
    missedRefresh = true;
    return;
  }
  // Reload as deep as the list already is, not just the first page: otherwise
  // every `mail:updated` — including the one each bulk action emits — snaps a
  // scrolled list back to 100 rows under the user.
  const depth = Math.min(
    Math.max(PAGE, Math.ceil(state.threads.length / PAGE) * PAGE),
    MAX_REFRESH,
  );
  const filter = state.listFilter;
  // Reading an unread message makes it read, and under "unread only" this
  // refresh would then pull its row out from under the reader. The row that
  // is open stays where it was until they move on to another.
  const openAt = filter === "unread" ? state.threads.findIndex(isOpenRow) : -1;
  const open = openAt >= 0 ? state.threads[openAt] : null;
  const below = new Set(state.threads.slice(openAt + 1).map(rowKey));
  // The core hands out 200 rows a call at most.
  const rows = await guard(async () => {
    const all: ThreadRow[] = [];
    while (all.length < depth) {
      const some = await fetchPage(folderId, all.length, Math.min(200, depth - all.length));
      all.push(...some);
      if (some.length < 200) break;
    }
    return all;
  });
  if (rows === null) return;
  // Switched folder or filter meanwhile: these rows are for the old view.
  if (state.selectedFolderId !== folderId || state.listFilter !== filter) return;
  shown(rows);
  if (open && isOpenRow(open) && !rows.some((r) => rowKey(r) === rowKey(open))) {
    // Above whatever was below it before, wherever that has moved to.
    const next = rows.findIndex((r) => below.has(rowKey(r)));
    const at = next < 0 ? rows.length : next;
    state.threads = [...rows.slice(0, at), open, ...rows.slice(at)];
  }
  pruneSelection();
}

/** The row whose mail is in the reading pane. */
function isOpenRow(row: ThreadRow): boolean {
  return row.messageId == null
    ? state.selectedMessageId === null && row.id === state.selectedThreadId
    : row.messageId === state.selectedMessageId;
}

async function selectFolder(id: number) {
  state.selectedFolderId = id;
  state.listFilter = "all";
  state.selectedThreadId = null;
  state.selectedMessageId = null;
  clearSelection();
  state.threadsLoading = true;
  try {
    const rows = await guard(() => fetchPage(id, 0));
    // A failed read must not leave the previous folder's mail under the new
    // folder's name — the list says "couldn't load" instead.
    if (state.selectedFolderId !== id) return;
    if (rows === null) {
      state.threads = [];
      state.fetched = 0;
    } else {
      shown(rows);
    }
  } finally {
    state.threadsLoading = false;
  }
}

let loadingMore = false;

async function loadMoreThreads() {
  // Scroll fires this repeatedly; a second call during the await would read
  // the same offset and append the same page twice (duplicate {#each} keys).
  if (state.selectedFolderId === null || loadingMore) return;
  const folderId = state.selectedFolderId;
  const grouped = state.groupThreads;
  const sort = state.listSort;
  const filter = state.listFilter;
  loadingMore = true;
  try {
    const more = await fetchPage(folderId, state.fetched);
    // The user may have switched folders (or grouping, or order) mid-fetch —
    // these rows belong to the previous view, don't append them to the new one.
    if (
      state.selectedFolderId !== folderId ||
      state.groupThreads !== grouped ||
      state.listSort !== sort ||
      state.listFilter !== filter
    )
      return;
    state.fetched += more.length;
    // A concurrent refresh can shift the offset; drop rows we already show.
    const seen = new Set(state.threads.map(rowKey));
    state.threads = [...state.threads, ...more.filter((t) => !seen.has(rowKey(t)))];
  } finally {
    loadingMore = false;
  }
}

function clearSelection() {
  state.selectedKeys = [];
  state.anchorKey = null;
}

/** Drop keys whose row is no longer on screen. `refreshThreads` truncates the
 *  list back to one page, so without this a selection could outlive its rows
 *  and act on mail the user can't see. */
function pruneSelection() {
  if (state.selectedKeys.length === 0) return;
  const live = new Set(state.threads.map(rowKey));
  state.selectedKeys = state.selectedKeys.filter((k) => live.has(k));
  if (state.anchorKey !== null && !live.has(state.anchorKey)) state.anchorKey = null;
}

/** Tick or untick one row. With `extend`, cover everything between the last
 *  ticked row and this one instead — a Shift+click range. */
function toggleRow(key: number, extend = false) {
  const anchor = state.anchorKey;
  if (extend && anchor !== null && anchor !== key) {
    const keys = state.threads.map(rowKey);
    const from = keys.indexOf(anchor);
    const to = keys.indexOf(key);
    if (from !== -1 && to !== -1) {
      const range = keys.slice(Math.min(from, to), Math.max(from, to) + 1);
      // A range always adds; dragging back over it should not clear what the
      // user just covered.
      const merged = new Set(state.selectedKeys);
      for (const k of range) merged.add(k);
      state.selectedKeys = [...merged];
      state.anchorKey = key;
      return;
    }
  }
  state.selectedKeys = selectedSet.has(key)
    ? state.selectedKeys.filter((k) => k !== key)
    : [...state.selectedKeys, key];
  state.anchorKey = key;
}

/** Select every row currently loaded — deliberately not "every message in the
 *  folder". Skim has no undo, so a bulk action must never reach mail that was
 *  never on screen. */
function selectAllLoaded() {
  state.selectedKeys = state.threads.map(rowKey);
  state.anchorKey = null;
}

/** Toggle thread grouping and reload the current folder in the new mode. */
async function setGroupThreads(on: boolean) {
  if (state.groupThreads === on) return;
  state.groupThreads = on;
  state.selectedThreadId = null;
  state.selectedMessageId = null;
  // Row keys mean different things in the two modes, so a selection cannot
  // survive the switch.
  clearSelection();
  if (state.selectedFolderId !== null) {
    state.threadsLoading = true;
    try {
      state.threads = await fetchPage(state.selectedFolderId, 0);
      state.fetched = state.threads.length;
    } finally {
      state.threadsLoading = false;
    }
  }
}

/** Order the list differently, remembered for every folder (fork addition). */
async function setListSort(sort: ListSort) {
  if (state.listSort === sort) return;
  state.listSort = sort;
  void api.setSetting("list_sort", sort).catch(() => {});
  if (state.selectedFolderId !== null) {
    state.threadsLoading = true;
    try {
      const folderId = state.selectedFolderId;
      const rows = await guard(() => fetchPage(folderId, 0));
      if (rows !== null && state.listSort === sort && state.selectedFolderId === folderId) shown(rows);
    } finally {
      state.threadsLoading = false;
    }
  }
}

/** Narrow the list to unread, with files, or starred — or back to all (fork
 *  addition). Holds until the folder changes. */
async function setListFilter(filter: ListFilter) {
  if (state.listFilter === filter) return;
  state.listFilter = filter;
  const folderId = state.selectedFolderId;
  if (folderId === null) return;
  state.threadsLoading = true;
  try {
    const rows = await guard(() => fetchPage(folderId, 0));
    if (rows === null || state.listFilter !== filter || state.selectedFolderId !== folderId) return;
    shown(rows);
    pruneSelection();
  } finally {
    state.threadsLoading = false;
  }
}

function asListSort(value: string | undefined): ListSort {
  return value === "oldest" || value === "sender" ? value : "newest";
}

/** What is being archived, deleted… at the moment: see `fileHighlighted`. */
const filing = new Set<string>();
const filingKey = (h: Highlighted) => `${h.threadId}/${h.messageId}`;

export const mail = {
  get booted() {
    return state.booted;
  },
  /** The active account — the mailbox the whole UI currently shows.
   *  `null` in the unified view, which spans every mailbox. */
  get account() {
    return activeAccount();
  },
  /** Whether the unified ("All inboxes") view is active. */
  get unified() {
    return isUnified();
  },
  get accounts() {
    return state.accounts;
  },
  /** Lowercased addresses the user owns in the current scope — for
   *  "is this message mine?" checks. */
  get myEmails(): string[] {
    return (isUnified() ? state.accounts : state.accounts.filter((a) => a.id === state.activeAccountId))
      .map((a) => a.email.toLowerCase());
  },
  get folders() {
    return state.folders;
  },
  get threads() {
    return state.threads;
  },
  get selectedFolderId() {
    return state.selectedFolderId;
  },
  get selectedThreadId() {
    return state.selectedThreadId;
  },
  set selectedThreadId(id: number | null) {
    state.selectedThreadId = id;
  },
  get selectedMessageId() {
    return state.selectedMessageId;
  },
  set selectedMessageId(id: number | null) {
    state.selectedMessageId = id;
  },
  get groupThreads() {
    return state.groupThreads;
  },
  get listSort() {
    return state.listSort;
  },
  get listFilter() {
    return state.listFilter;
  },
  get selectedFolder() {
    return state.folders.find((f) => f.id === state.selectedFolderId) ?? null;
  },
  /** What the list shown is: the trash, the drafts… (null: one's own folder). */
  get listRole(): string | null {
    return mail.selectedFolder?.role ?? state.windowRole;
  },
  /** "Mark all read" knows what it is about: in the view of all mailboxes one
   *  of the user's own folders is only the one of them. */
  get canMarkFolderRead(): boolean {
    return !isUnified() || !!mail.selectedFolder?.role;
  },

  // What the keys and the buttons act on when nothing is ticked: one message
  // when one is open — grouping off, or picked out of a conversation — else
  // the conversation. Taken once, since finding its messages takes a moment in
  // which another row may be clicked.
  get highlighted(): Highlighted | null {
    return state.selectedThreadId === null
      ? null
      : { threadId: state.selectedThreadId, messageId: state.selectedMessageId };
  },
  /** What deleting conversations throws away: what is in the folder on screen.
   *  One's own answers stay in Sent. */
  idsHere(threadIds: number[]): Promise<number[]> {
    const folder = mail.selectedFolder;
    const id = state.selectedFolderId;
    if (id === null) return Promise.resolve([]);
    return api.threadMessagesHere(threadIds, id, folder?.role === null ? folder.displayName : null);
  },
  async idsOf(h: Highlighted): Promise<number[]> {
    return h.messageId !== null ? [h.messageId] : api.threadMessageIds(h.threadId, mail.listRole);
  },
  /** The rows that go with it. A message out of a conversation has none. */
  rowsOf(h: Highlighted): number[] {
    if (h.messageId === null) return mail.rowKeysForThread(h.threadId);
    return state.groupThreads ? [] : [h.messageId];
  },
  /** Archive, delete… what is highlighted: it leaves the list at once. */
  async fileHighlighted(action: (ids: number[]) => Promise<unknown>) {
    const h = mail.highlighted;
    // A second press while its messages are looked up is for the same ones —
    // and what is thrown away twice is gone for good.
    if (!h || filing.has(filingKey(h))) return;
    filing.add(filingKey(h));
    try {
      const deleting = action === api.deleteMessages;
      const ids = await (deleting && h.messageId === null ? mail.idsHere([h.threadId]) : mail.idsOf(h));
      if (ids.length === 0) return;
      // Not in the trash: a second press there would be the end of a message
      // nobody has looked at.
      mail.removeRowsFromList(mail.rowsOf(h), mail.listRole !== "trash");
      if (state.selectedThreadId === h.threadId && state.selectedMessageId === h.messageId) {
        state.selectedThreadId = null;
        state.selectedMessageId = null;
      }
      void action(ids);
    } finally {
      filing.delete(filingKey(h));
    }
  },
  /** Whether it is starred and read: the one message, when it is about one. A
   *  row stands for its conversation, in which another may be starred. */
  get highlightedFlags(): { isStarred: boolean; isRead: boolean } | null {
    const id = state.selectedMessageId;
    // Found by a search, it may not be among the rows that are loaded.
    if (id === null)
      return (
        mail.selectedThread ??
        (state.opened.length > 0
          ? { isStarred: state.opened.some((m) => m.isStarred), isRead: state.opened.every((m) => m.isRead) }
          : null)
      );
    return (
      (state.groupThreads ? null : state.threads.find((t) => t.messageId === id)) ??
      state.opened.find((m) => m.id === id) ??
      mail.selectedThread
    );
  },
  /** The messages of the conversation in the reading pane, as last known. */
  set opened(messages: { id: number; isStarred: boolean; isRead: boolean }[]) {
    state.opened = messages.map(({ id, isStarred, isRead }) => ({ id, isStarred, isRead }));
  },
  async toggleHighlighted(flag: "isStarred" | "isRead") {
    const h = mail.highlighted;
    const flags = mail.highlightedFlags;
    if (!h || !flags) return;
    const on = !flags[flag];
    const patch = { [flag]: on };
    const whole = h.messageId === null;
    state.opened = state.opened.map((m) => (whole || m.id === h.messageId ? { ...m, ...patch } : m));
    if (h.messageId === null) mail.patchThreadRow(h.threadId, patch);
    // The row of a conversation follows once the list is read again.
    else if (!state.groupThreads) mail.patchRows([h.messageId], patch);
    const ids = await mail.idsOf(h);
    await (flag === "isStarred" ? api.setStarred(ids, on) : api.markRead(ids, on));
  },

  // ── Bulk selection ────────────────────────────────────────────────────────
  /** The ticked rows themselves. Derived from the live list, so a row that has
   *  gone (refresh, optimistic removal) can never be acted on. */
  get selectedRows(): ThreadRow[] {
    return state.selectedKeys.length === 0
      ? []
      : state.threads.filter((t) => selectedSet.has(rowKey(t)));
  },
  get selectionCount() {
    return this.selectedRows.length;
  },
  /** True once anything is ticked — the list shows checkboxes on every row and
   *  the header turns into the action bar. */
  get selecting() {
    return state.selectedKeys.length > 0;
  },
  /** Move is the one bulk action that cannot span mailboxes: IMAP has no
   *  cross-account MOVE, so `move_targets` returns nothing for such a set. */
  get selectionSpansAccounts() {
    const rows = this.selectedRows;
    return rows.length > 1 && rows.some((t) => t.accountId !== rows[0].accountId);
  },
  isSelected: (key: number) => selectedSet.has(key),
  /** Every loaded row belonging to a thread, for the actions that still work
   *  one conversation at a time. */
  rowKeysForThread: (threadId: number) =>
    state.threads.filter((t) => t.id === threadId).map(rowKey),
  toggleRow,
  selectAllLoaded,
  clearSelection,

  get selectedThread() {
    return state.threads.find((t) => t.id === state.selectedThreadId) ?? null;
  },
  get syncState() {
    return state.syncState;
  },
  get syncTrouble() {
    return state.syncTrouble;
  },
  get syncMessage() {
    return state.syncMessage;
  },
  get syncProgress() {
    return state.syncProgress;
  },
  get lastChecked() {
    return state.lastChecked;
  },
  /** Fork: one mailbox's connection state and when it last checked, for the
   *  settings page. Reads the reactive aggregate first so callers re-run when
   *  any engine reports. */
  accountStatus(accountId: string): SyncStatus & { checkedAt: number | null } {
    void state.syncState;
    void state.lastChecked;
    const s = syncByAccount.get(accountId);
    return {
      state: s?.state ?? "idle",
      message: s?.message ?? null,
      reason: s?.reason ?? null,
      checkedAt: checkedByAccount.get(accountId) ?? null,
    };
  },
  get syncRequested() {
    return state.syncRequested;
  },
  get opError() {
    return state.opError;
  },
  get filed() {
    return state.filed;
  },
  async undoFiling() {
    const filed = state.filed;
    if (!filed) return;
    clearFiled();
    try {
      if (await api.undoFiling(filed.id)) showOpError(t("filed.send_again"), true);
    } catch (e) {
      showOpError(errorCode(e) === "too_late" ? t("filed.too_late") : t("ops.failed"));
    }
  },
  get heldSend() {
    return state.heldSend;
  },
  get unsent() {
    return state.unsent;
  },
  get waitingSends() {
    return state.waitingSends;
  },
  /** Open the oldest letter that could not be sent, or was cut short — of
   *  those that are not open already. */
  async openUnsent(interrupted = false) {
    const these = state.unsent.filter((u) => u.interrupted === interrupted);
    const first = these.find((u) => !u.open) ?? these[0];
    if (first) await api.openComposeWindow(first.draftId).catch(() => {});
  },
  /** Stop trying to send the letter that waits, and open it. */
  async openWaiting() {
    const op = state.waitingSends.op;
    if (op === null) return;
    try {
      await api.openComposeWindow(await api.stopWaiting(op));
    } catch (e) {
      const code = errorCode(e);
      showOpError(
        t(
          code === "too_late"
            ? "compose.undo_too_late"
            : code === "busy"
              ? "compose.waiting_busy"
              : "ops.failed",
        ),
      );
    }
  },
  /** Take the held send back and reopen it in a compose window. */
  async undoSend() {
    const held = state.heldSend;
    if (!held) return;
    clearHeld();
    try {
      const draftId = await api.undoSend(held.opId);
      await api.openComposeWindow(draftId);
    } catch (e) {
      showOpError(
        errorCode(e) === "too_late" ? t("compose.undo_too_late") : t("ops.failed"),
      );
    }
  },
  dismissOpError() {
    state.opError = null;
    if (opErrorTimer) {
      clearTimeout(opErrorTimer);
      opErrorTimer = null;
    }
  },
  /** Surface a failure the user should know about, from outside this store. */
  noteError(message: string) {
    showOpError(message);
  },
  get threadsLoading() {
    return state.threadsLoading;
  },
  get loadFailed() {
    return state.loadFailed;
  },
  retryLoad,

  /** App start: find the accounts and begin listening. Returns as soon as the
   *  shell knows which mailboxes exist — that is all it needs to draw itself.
   *  Folders and the first page of mail are queries against a database the
   *  startup sync is busy filling, so they can take a while; they land on their
   *  own rather than holding the whole window back. */
  async boot() {
    await attachListeners();
    // Thread grouping preference (default on when the key is absent).
    const settings = await api.getSettings();
    state.groupThreads = settings.group_threads !== "off";
    state.listSort = asListSort(settings.list_sort);
    state.accounts = await api.listAccounts();
    // Restore the last scope; self-heal a stale id. With 2+ mailboxes the
    // unified view is the default — a concrete saved choice is respected,
    // anything else (unified, stale, missing) lands in "All inboxes".
    const saved = settings.active_account;
    const savedAccount = state.accounts.find((a) => a.id === saved)?.id;
    state.activeAccountId =
      state.accounts.length > 1
        ? (savedAccount ?? UNIFIED)
        : (savedAccount ?? state.accounts[0]?.id ?? null);
    state.booted = true;
    if (state.activeAccountId === null) return;
    // The list holds its loading state from here until the folders land, so a
    // mailbox that has plenty is never captioned "nothing here" on the way in.
    state.threadsLoading = true;
    void (async () => {
      try {
        await refreshFolders();
        // A cold-start toast click may have queued a thread to open (the
        // mail:open-thread event fired before listeners were attached). It
        // reads the folders, so it waits for them — not for boot().
        const pending = await api.takePendingOpen();
        if (pending) await openLocation(pending.folderId, pending.threadId, pending.messageId);
      } catch {
        showOpError(t("ops.failed"));
      } finally {
        state.threadsLoading = false;
      }
      // Sync events that fired while there was still no mailbox (or no folder)
      // to refresh. There is now — collect them into one pass, instead of
      // leaving the list a poll interval behind the mail it already has.
      if (missedRefresh) {
        missedRefresh = false;
        await refreshFolders();
        await refreshThreads();
      }
    })();
  },

  /** Called right after onboarding or settings connects a mailbox. A second
   *  mailbox turns on the unified view — that's its default experience. */
  /** Swap in an account row the user just edited (name / signature). */
  accountUpdated(account: Account) {
    state.accounts = state.accounts.map((a) => (a.id === account.id ? account : a));
  },

  async accountAdded(account: Account) {
    state.accounts = [...state.accounts, account];
    if (state.activeAccountId === UNIFIED) {
      // Already unified — just fold the new mailbox in as it syncs.
      void refreshFolders();
      void refreshThreads();
      return;
    }
    await switchAccount(state.accounts.length > 1 ? UNIFIED : account.id);
  },

  /** Called right after settings disconnects a mailbox. */
  async accountRemoved(id: string) {
    state.accounts = state.accounts.filter((a) => a.id !== id);
    syncByAccount.delete(id);
    if (state.accounts.length === 0) {
      // Last mailbox gone — a clean reload lands on onboarding.
      window.location.reload();
      return;
    }
    if (state.activeAccountId === id) {
      state.activeAccountId = null;
      await switchAccount(state.accounts.length > 1 ? UNIFIED : state.accounts[0].id);
    } else if (state.activeAccountId === UNIFIED) {
      if (state.accounts.length === 1) {
        // Unified collapses back to the lone mailbox.
        await switchAccount(state.accounts[0].id);
      } else {
        await refreshFolders();
        await refreshThreads();
      }
    }
  },

  /** Colored dot + letter identifying a row's mailbox in the unified list.
   *  Colors follow the stable account order and repeat past five. */
  accountBadge(accountId: string): { letter: string; color: number } | null {
    const i = state.accounts.findIndex((a) => a.id === accountId);
    if (i < 0) return null;
    return { letter: state.accounts[i].email[0]?.toLowerCase() ?? "?", color: (i % 5) + 1 };
  },

  /** Which mailbox a fresh compose should send from: the active one, or in
   *  the unified view the mailbox the user last sent from. */
  async composeAccountId(): Promise<string | undefined> {
    if (!isUnified()) return activeAccount()?.id;
    const last = (await api.getSettings()).last_from_account;
    return state.accounts.find((a) => a.id === last)?.id ?? state.accounts[0]?.id;
  },

  selectFolder,
  refreshFolders,
  loadMoreThreads,
  refreshThreads,
  setGroupThreads,
  setListSort,
  setListFilter,
  switchAccount,
  openLocation,
  // In the unified view the active account is null, so this syncs every engine.
  syncNow: () => api.syncNow(activeAccount()?.id),

  /** Mark everything unread in the folder in view as read — the header's
   *  unread count and Shift+C. The list and the count clear at once; the
   *  backend queues the same flag change as marking one message. */
  async markFolderRead() {
    const folder = state.folders.find((f) => f.id === state.selectedFolderId);
    if (!folder || folder.unreadCount === 0) return;
    const unified = isUnified();
    if (unified && !folder.role) return;
    const threads = state.threads;
    state.threads = threads.map((t) => (t.isRead ? t : { ...t, isRead: true }));
    folder.unreadCount = 0;
    try {
      await api.markFolderRead(unified ? null : folder.id, unified ? folder.role : null);
    } catch (e) {
      state.threads = threads;
      void refreshFolders();
      showOpError(String((e as { message?: string })?.message ?? e));
    }
  },

  /** The send/receive button and F9: send what is waiting and check for new
   *  mail now. The mascot shows at once; the engine's own status takes over as
   *  soon as it answers, and a silent engine cannot leave it spinning. */
  async sendReceive() {
    if (state.syncState === "syncing") return;
    state.syncRequested = true;
    if (syncRequestTimer) clearTimeout(syncRequestTimer);
    syncRequestTimer = setTimeout(endSyncRequest, 15_000);
    try {
      await api.syncNow(activeAccount()?.id);
    } catch {
      endSyncRequest();
    }
  },

  /** Optimistically drop a thread from the visible list (archive/delete).
   *  Every row of the thread goes: the callers all act on the whole thread. */
  removeThreadFromList(threadId: number) {
    const gone = state.threads.filter((t) => t.id === threadId).map(rowKey);
    state.threads = state.threads.filter((t) => t.id !== threadId);
    if (state.selectedThreadId === threadId) {
      state.selectedThreadId = null;
      state.selectedMessageId = null;
    }
    if (gone.length > 0) {
      const dropped = new Set(gone);
      state.selectedKeys = state.selectedKeys.filter((k) => !dropped.has(k));
    }
  },

  /** Optimistically drop specific rows — the bulk path, which acts on exactly
   *  the rows that were ticked rather than on whole threads. */
  /** With `advance`, the row that comes into the place of the one that was open
   *  is opened: going through one's mail is one key after another. */
  removeRowsFromList(keys: number[], advance = false) {
    const dropped = new Set(keys);
    const at = state.threads.findIndex((t) => dropped.has(rowKey(t)));
    const wasHighlighted = state.threads.some(
      (t) =>
        dropped.has(rowKey(t)) &&
        (state.groupThreads
          ? t.id === state.selectedThreadId
          : t.messageId === state.selectedMessageId),
    );
    state.threads = state.threads.filter((t) => !dropped.has(rowKey(t)));
    if (wasHighlighted) {
      // At the end of the list it is the one above.
      const next = advance ? (state.threads[at] ?? state.threads[at - 1]) : undefined;
      state.selectedThreadId = next?.id ?? null;
      state.selectedMessageId = next?.messageId ?? null;
    }
    state.selectedKeys = state.selectedKeys.filter((k) => !dropped.has(k));
    if (state.anchorKey !== null && dropped.has(state.anchorKey)) state.anchorKey = null;
  },

  /** Optimistically patch a thread row in the visible list. */
  /** Boot a message window: one conversation, no list, no listeners. Every
   *  connected address counts as "mine", whichever list it was opened from. The
   *  one row stands in for the list so star/read state has somewhere to live,
   *  and archiving it clears the selection — the window's cue to close. */
  async openStandalone(folderId: number, threadId: number, messageId: number | null, grouped: boolean) {
    state.accounts = await api.listAccounts();
    state.activeAccountId = state.accounts.length > 1 ? UNIFIED : (state.accounts[0]?.id ?? null);
    state.groupThreads = grouped;
    state.selectedFolderId = folderId;
    state.windowRole = (await api.folderRef(folderId).catch(() => null))?.role ?? null;
    const detail = await api.getThread(threadId, messageId, folderId);
    const last = detail.messages[detail.messages.length - 1];
    if (last) {
      const about = grouped ? detail.messages : detail.messages.filter((m) => m.id === messageId);
      state.threads = [
        {
          id: threadId,
          messageId: grouped ? null : messageId,
          accountId: state.activeAccountId ?? "",
          fromName: last.from.name ?? last.from.addr,
          fromAddr: last.from.addr,
          subject: detail.subject,
          snippet: "",
          date: last.date,
          isRead: about.every((m) => m.isRead),
          isStarred: about.some((m) => m.isStarred),
          hasAttachments: false,
          messageCount: detail.messages.length,
        },
      ];
    }
    state.selectedThreadId = threadId;
    state.selectedMessageId = grouped ? null : messageId;
    state.booted = true;
  },

  patchThreadRow(threadId: number, patch: Partial<ThreadRow>) {
    state.threads = state.threads.map((t) => (t.id === threadId ? { ...t, ...patch } : t));
  },

  /** Optimistically patch specific rows — the bulk counterpart, which touches
   *  exactly the ticked rows rather than every row of their threads. */
  patchRows(keys: number[], patch: Partial<ThreadRow>) {
    const touched = new Set(keys);
    const open = state.threads.find((t) => t.id === state.selectedThreadId && touched.has(rowKey(t)));
    if (open && patch.isRead !== undefined) {
      const { isRead } = patch;
      const only = open.messageId ?? null;
      state.opened = state.opened.map((m) => (only === null || m.id === only ? { ...m, isRead } : m));
    }
    state.threads = state.threads.map((t) => (touched.has(rowKey(t)) ? { ...t, ...patch } : t));
  },
};

setTrashInView(() => mail.listRole === "trash");
