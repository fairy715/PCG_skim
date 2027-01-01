// Sent mail being followed: waiting for an answer past its day, or answered
// and not yet marked done (fork addition). The
// list is read again whenever the mailbox changes (a reply may have come) and
// when the window comes back to the front (a day may have passed): no timer.
import { listen } from "@tauri-apps/api/event";
import { api, type FollowUp } from "../api";

const state = $state({ items: [] as FollowUp[] });
let started = false;

async function refresh() {
  try {
    state.items = await api.dueFollowUps();
  } catch {
    // Best effort: a reminder that shows a little late is no harm.
  }
}

export const followUps = {
  get items() {
    return state.items;
  },
  refresh,
  async dismiss(id: number) {
    state.items = state.items.filter((f) => f.id !== id);
    await api.dismissFollowUp(id).catch(() => {});
  },
  init() {
    if (started) return;
    started = true;
    void refresh();
    void listen("folders:updated", () => void refresh());
    window.addEventListener("focus", () => void refresh());
  },
};
