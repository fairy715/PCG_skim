import { api } from "../api";
import type { Lightness, Temperature, Theme } from "../types";

const media = window.matchMedia("(prefers-color-scheme: dark)");

/** AI actions the reading pane exposes to the global keyboard handler. */
type ReadingAiActions = { ask: () => void; translate: () => void };
let readingAi: ReadingAiActions | null = null;

/** Message currently open in the reading pane. The palette chat reads it once
 * when a session starts; App tracks it to know whether the chat about that
 * email is on screen, so it has to be reactive. */
let openMessageId = $state<number | null>(null);

/** What the folder picker is about to move. Carried in the store rather than as
 *  props, so the toolbar button, the V shortcut and the palette all open the
 *  same picker with the same context. */
/** `rowKeys` are the list rows to drop once the move is confirmed — a whole
 *  thread's worth for the single-message callers, exactly the ticked rows for a
 *  bulk move. Plural because the picker now files a selection too. */
export type MoveRequest = { rowKeys: number[]; messageIds: number[] };

/** Folder whose name is being edited (or which is being deleted). Always one of
 *  the user's own folders — provider folders have no editor. */
export type FolderEdit = { id: number; name: string };

const state = $state({
  /** Warm (quiet-zine) vs cold (classic) neutrals. */
  temperature: "warm" as Temperature,
  lightness: "light" as Lightness,
  settingsOpen: false,
  settingsSignIn: null as string | null,
  /** Address book panel (fork addition). */
  contactsOpen: false,
  /** AI Recap panel occupies the reading pane while open. */
  recapOpen: false,
  /** Keyboard-shortcuts cheat sheet overlay. */
  shortcutsOpen: false,
  /** Left menu collapsed to an icon-only rail. */
  sidebarCollapsed: false,
  zoom: 100,
  /** Open folder picker, and the thread it will file. */
  movePicker: null as MoveRequest | null,
  /** Open rename/delete dialog, and the folder it acts on. */
  folderEditor: null as FolderEdit | null,
});

/** Parse a persisted theme string into the two axes, migrating legacy values.
 *  Legacy (single-axis) values map onto the cold palette so existing users keep
 *  their look; "system" is resolved once against the OS (auto-switching is gone).
 *  Anything unknown/empty falls back to the new default, warm-light. */
function parseTheme(raw: string | undefined): { temperature: Temperature; lightness: Lightness } {
  switch (raw) {
    case "cold-light":
    case "cold-dark":
    case "warm-light":
    case "warm-dark": {
      const [temperature, lightness] = raw.split("-") as [Temperature, Lightness];
      return { temperature, lightness };
    }
    case "light":
      return { temperature: "cold", lightness: "light" };
    case "dark":
      return { temperature: "cold", lightness: "dark" };
    case "system":
      return { temperature: "cold", lightness: media.matches ? "dark" : "light" };
    default:
      return { temperature: "warm", lightness: "light" };
  }
}

function serialize(): Theme {
  return `${state.temperature}-${state.lightness}`;
}

function applyTheme() {
  // One attribute carries both axes, e.g. "warm-dark". Exactly one token block
  // in tokens.css matches at a time, so there is no specificity/order guessing.
  document.documentElement.dataset.theme = serialize();
}

applyTheme();

/** How large everything is drawn, in percent (fork addition). */
export const ZOOMS = [90, 100, 110, 125, 150];

function applyZoom() {
  if (!("__TAURI_INTERNALS__" in window)) return;
  void import("@tauri-apps/api/webview")
    .then((w) => w.getCurrentWebview().setZoom(state.zoom / 100))
    .catch(() => {});
}

// As in a browser, in every window.
window.addEventListener("keydown", (e) => {
  if (!(e.ctrlKey || e.metaKey) || e.altKey || e.shiftKey !== (e.key === "+" && e.code === "Equal")) return;
  const at = ZOOMS.indexOf(state.zoom);
  const next =
    e.key === "+" || e.key === "="
      ? ZOOMS[at + 1]
      : e.key === "-"
        ? ZOOMS[at - 1]
        : e.key === "0"
          ? 100
          : null;
  if (next === null) return;
  e.preventDefault();
  if (next !== undefined) ui.setZoom(next);
});

export const ui = {
  get zoom() {
    return state.zoom;
  },
  /** Apply the stored size (boot path). */
  hydrateZoom(raw: string | undefined) {
    const zoom = Number(raw);
    if (!ZOOMS.includes(zoom) || zoom === state.zoom) return;
    state.zoom = zoom;
    applyZoom();
  },
  setZoom(zoom: number) {
    state.zoom = zoom;
    applyZoom();
    void api.setSetting("zoom", String(zoom)).catch(() => {});
  },
  get temperature() {
    return state.temperature;
  },
  get lightness() {
    return state.lightness;
  },
  /** Resolved light/dark. Consumed by HtmlViewer for email-body rendering. */
  get effective() {
    return state.lightness;
  },
  /** Full persisted value, e.g. "warm-light". */
  get theme(): Theme {
    return serialize();
  },
  /** Apply both axes. Does not persist — callers persist (mirrors old contract). */
  setTheme(temperature: Temperature, lightness: Lightness) {
    state.temperature = temperature;
    state.lightness = lightness;
    applyTheme();
  },
  /** Boot path: apply a persisted (possibly legacy) value, return the normalized
   *  string so the caller can write it back only when it actually changed. */
  hydrate(raw: string | undefined): Theme {
    const { temperature, lightness } = parseTheme(raw);
    state.temperature = temperature;
    state.lightness = lightness;
    applyTheme();
    return serialize();
  },
  /** Command-palette "Toggle theme": flip lightness, keep temperature. */
  cycleTheme() {
    this.setTheme(state.temperature, state.lightness === "light" ? "dark" : "light");
    void api.setSetting("theme", serialize()).catch(() => {});
  },
  get settingsOpen() {
    return state.settingsOpen;
  },
  /** With an account, its way of signing in is what is to be put right. */
  openSettings(signIn: string | null = null) {
    state.settingsSignIn = signIn;
    state.settingsOpen = true;
  },
  get settingsSignIn() {
    return state.settingsSignIn;
  },
  closeSettings() {
    state.settingsOpen = false;
  },
  get contactsOpen() {
    return state.contactsOpen;
  },
  openContacts() {
    state.contactsOpen = true;
  },
  closeContacts() {
    state.contactsOpen = false;
  },
  get recapOpen() {
    return state.recapOpen;
  },
  openRecap() {
    state.recapOpen = true;
  },
  closeRecap() {
    state.recapOpen = false;
  },
  get shortcutsOpen() {
    return state.shortcutsOpen;
  },
  openShortcuts() {
    state.shortcutsOpen = true;
  },
  closeShortcuts() {
    state.shortcutsOpen = false;
  },
  get sidebarCollapsed() {
    return state.sidebarCollapsed;
  },
  /** Apply the collapsed state without persisting (boot path). */
  setSidebarCollapsed(collapsed: boolean) {
    state.sidebarCollapsed = collapsed;
  },
  /** Toggle the left rail and persist the choice. */
  toggleSidebar() {
    state.sidebarCollapsed = !state.sidebarCollapsed;
    void api.setSetting("sidebar_collapsed", state.sidebarCollapsed ? "on" : "off").catch(() => {});
  },
  get movePicker() {
    return state.movePicker;
  },
  openMove(request: MoveRequest) {
    state.movePicker = request;
  },
  closeMove() {
    state.movePicker = null;
  },
  get folderEditor() {
    return state.folderEditor;
  },
  openFolderEditor(folder: FolderEdit) {
    state.folderEditor = folder;
  },
  closeFolderEditor() {
    state.folderEditor = null;
  },
  get readingAi() {
    return readingAi;
  },
  setReadingAi(actions: ReadingAiActions | null) {
    readingAi = actions;
  },
  get openMessageId() {
    return openMessageId;
  },
  setOpenMessage(id: number | null) {
    openMessageId = id;
  },
};
