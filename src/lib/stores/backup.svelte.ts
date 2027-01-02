// The automatic backup (fork addition): how it stands, for the card in
// Settings and the line in the sidebar. The backend says when it has changed.
import { listen } from "@tauri-apps/api/event";
import { api, type BackupStatus } from "../api";

const state = $state({
  status: null as BackupStatus | null,
  /** The moment the mailbox was brought back to, until the user has seen it. */
  restoredFrom: null as number | null,
});
let started = false;

async function refresh() {
  try {
    state.status = await api.backupStatus();
  } catch {
    // Best effort: asked again with the next change.
  }
}

export const backup = {
  get status() {
    return state.status;
  },
  get restoredFrom() {
    return state.restoredFrom;
  },
  refresh,
  init() {
    if (started) return;
    started = true;
    void refresh();
    void api.restoredFrom(false).then((at) => (state.restoredFrom = at)).catch(() => {});
    void listen("backup:updated", () => void refresh());
    // A week may have gone by.
    window.addEventListener("focus", () => void refresh());
  },
  forgetRestored() {
    state.restoredFrom = null;
    void api.restoredFrom(true).catch(() => {});
  },
};
