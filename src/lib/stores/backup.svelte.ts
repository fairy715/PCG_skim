// The automatic backup (fork addition): how it stands, for the card in
// Settings and the line in the sidebar. The backend says when it has changed.
import { listen } from "@tauri-apps/api/event";
import { api, backupError, isNas, type BackupStatus, type Restored } from "../api";

const state = $state({
  status: null as BackupStatus | null,
  /** What a restore did, until the user has seen it. */
  restored: null as Restored | null,
  /** Why the restore that was begun in this window failed. */
  restoreError: "",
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
  get restored() {
    return state.restored;
  },
  get restoreError() {
    return state.restoreError;
  },
  /** The app starts again: this does not come back unless it failed. Kept
   *  here, so that a window closed meanwhile does not take the reason along. */
  async restore(path: string, at: number) {
    state.restoreError = "";
    try {
      await api.restoreBackup(path, at);
    } catch (e) {
      state.restoreError = backupError(e, true, isNas(path));
    }
    await refresh();
  },
  refresh,
  init() {
    if (started) return;
    started = true;
    void refresh();
    void api.restoredFrom(false).then((r) => (state.restored = r)).catch(() => {});
    void listen("backup:updated", () => void refresh());
    // A week may have gone by.
    window.addEventListener("focus", () => void refresh());
  },
  forgetRestoreError() {
    state.restoreError = "";
  },
  forgetRestored() {
    state.restored = null;
    void api.restoredFrom(true).catch(() => {});
  },
};
