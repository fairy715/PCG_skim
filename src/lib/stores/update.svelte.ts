import { check, type Update } from "@tauri-apps/plugin-updater";
import { api } from "../api";
import { signedAs } from "../updateTrust";

/** Wall-clock gate between real checks against GitHub. The app lives in the
 * tray for days, so the timestamp persists across restarts — a fresh boot
 * doesn't re-poll if yesterday's tick already did. */
const CHECK_EVERY_MS = 24 * 60 * 60 * 1000;
/** Let the boot mail sync win the first minute of network and CPU. */
const FIRST_TICK_MS = 60_000;
/** How often the gate is re-evaluated while the app keeps running. */
const TICK_MS = 60 * 60 * 1000;

type UpdateStatus = "idle" | "available" | "downloading" | "ready" | "installing" | "error";

/** How long the pre-install cleanup may take before the update goes ahead
 *  regardless: more than the ten seconds a letter that is going out is given
 *  to finish. A database busy enough to miss this deadline is exactly the
 *  database the user is trying to escape by updating. */
const PREPARE_BUDGET_MS = 15_000;
/** Fork: a downloaded update installs itself — silently, the app restarting
 *  into the new version — once the window is put away in the tray or the
 *  computer has been left alone this long. Looked at this often. */
const AWAY_SECS = 10 * 60;
const MOMENT_EVERY_MS = 60_000;

const state = $state({
  status: "idle" as UpdateStatus,
  version: null as string | null,
  /** 0..1 while downloading; -1 when the total size is unknown. */
  progress: 0,
  /** The download started on its own (fork): nothing to show unless it fails. */
  background: false,
  /** Asked to restart while mail is being exported (fork). */
  held: false,
  /** Set on the first boot after an update (fork): "updated to vX". */
  installed: null as string | null,
});

/** Plugin handle for the offered release (a Rust-side resource). Non-reactive —
 * only the banner state machine touches it. */
let update: Update | null = null;
let dismissed = "";
let lastCheck = 0;
let started = false;
/** Installed through a package manager, which owns the version. */
let managed = false;
let momentTimer: ReturnType<typeof setInterval> | null = null;

/** Stream the installer into memory (nothing touches disk, so a quit before
 * installing leaves no junk). `background`: started by the daily check rather
 * than a click — a failure then just leaves the offer in the sidebar. */
async function download(background: boolean) {
  if (!update || state.status === "downloading" || state.status === "ready") return;
  state.status = "downloading";
  state.background = background;
  state.progress = 0;
  let total = 0;
  let got = 0;
  try {
    await update.download((event) => {
      if (event.event === "Started") {
        total = event.data.contentLength ?? 0;
      } else if (event.event === "Progress") {
        got += event.data.chunkLength;
        state.progress = total > 0 ? got / total : -1;
      }
    });
    state.status = "ready";
    watchForMoment();
  } catch {
    state.status = background ? "available" : "error";
  } finally {
    state.background = false;
  }
}

/** Fork: once an update is downloaded, install it at the first moment nobody
 * would be interrupted — window in the tray or minimized, or no keyboard or
 * mouse for AWAY_SECS — and never while a message is being written in its own
 * window or is still on its way out, or mail is being imported or exported. The "Restart" button stays for anyone who
 * wants it now. */
function watchForMoment() {
  if (momentTimer) return;
  momentTimer = setInterval(async () => {
    if (state.status !== "ready") return;
    try {
      const m = await api.updateMoment();
      state.held &&= m.exporting;
      if (m.busy || (!m.hidden && m.idleSecs < AWAY_SECS)) return;
      // Hidden: come back in the tray, as it was. Away from a visible window:
      // come back visible, so the screen they return to looks the same.
      void install(!m.hidden);
    } catch {
      // Ask again next minute.
    }
  }, MOMENT_EVERY_MS);
}

/** Silent NSIS install (`installMode: "quiet"`, fork): no installer window;
 * the plugin exits this process and the installer relaunches the app — code
 * after install() never runs on Windows, so reaching the end of this function
 * at all means the install failed. `show`: whether the window comes back. */
async function install(show: boolean) {
  if (!update || state.status === "installing") return;
  // Before anything that can wait: the click has to land visibly, and the
  // banner has to stop being a button. Firing install() twice would extract
  // and launch two installers that then race to overwrite each other.
  state.status = "installing";
  // An export would be cut short for good, whoever asked for the restart. The
  // button says so, and watchForMoment takes it from there: by the time the
  // export is over a letter may be open, or its folder still on the screen.
  const moment = await api.updateMoment().catch(() => null);
  state.held = moment?.exporting ?? false;
  if (state.held) {
    state.status = "ready";
    return;
  }
  // Park the engines, persist the relaunch flag, fold the WAL back in — the
  // installer kills this process, so it is now or never. On a budget: a
  // stuck database must not be able to swallow the update.
  await Promise.race([
    api.prepareUpdate(show).catch(() => {}),
    new Promise((done) => setTimeout(done, PREPARE_BUDGET_MS)),
  ]);
  try {
    await update.install();
  } catch {
    // Falls through to the error state below.
  }
  void api.updateNotInstalled().catch(() => {});
  state.status = "error";
}

/** How long one update server gets to answer (fork). The servers are asked in
 * turn — GitHub, then the one inside the factory network — and a computer
 * with no way out to the internet must not sit on the first for minutes. */
const CHECK_TIMEOUT_MS = 15_000;

/** Ask for an update, and believe the answer only when the installers on
 * offer were signed as the version it claims (see lib/updateTrust.ts) — an
 * offer that fails that is dropped as if there were none. */
async function offered(): Promise<Update | null> {
  const found = await check({ timeout: CHECK_TIMEOUT_MS });
  if (!found) return null;
  if (signedAs(found.rawJson, found.version)) return found;
  void found.close();
  throw new Error("update offer is not signed as the version it claims");
}

async function checkNow() {
  if (state.status !== "idle") return;
  try {
    const found = await offered();
    lastCheck = Date.now();
    void api.setSetting("update_last_check", String(lastCheck)).catch(() => {});
    if (found && found.version !== dismissed) {
      update = found;
      state.version = found.version;
      state.status = "available";
      void download(true);
    }
  } catch {
    // Offline, a server hiccup, or an offer that could not be believed —
    // stay quiet; lastCheck was not advanced, so a later hourly tick retries.
  }
}

export const updater = {
  get status() {
    return state.status;
  },
  get version() {
    return state.version;
  },
  get progress() {
    return state.progress;
  },
  get held() {
    return state.held;
  },

  /** Boot path. `settings` is the get_settings map (may be empty when the
   * boot fetch failed — checks then start from a clean slate). */
  init(settings: Record<string, string>) {
    if (started) return;
    started = true;
    // Installed through a package manager: it owns the version, so never
    // check and never offer — the banner would install a duplicate copy.
    // Fork: the first boot of a freshly installed update says so, once.
    if (settings.update_installed) {
      state.installed = settings.update_installed;
      void api.setSetting("update_installed", "").catch(() => {});
    }
    if (settings.update_managed === "1") {
      managed = true;
      return;
    }
    dismissed = settings.update_dismissed ?? "";
    lastCheck = Number(settings.update_last_check) || 0;
    const tick = () => {
      if (Date.now() - lastCheck >= CHECK_EVERY_MS) void checkNow();
    };
    setTimeout(() => {
      tick();
      setInterval(tick, TICK_MS);
    }, FIRST_TICK_MS);
  },

  /** "Update": fetch it now, in view. */
  download: () => download(false),

  /** "Restart": install now; the window comes back on the new version. */
  restart: () => install(true),

  /** The download running on its own, out of sight (fork). */
  get background() {
    return state.background;
  },

  /** "Updated to vX", shown once after an update installed (fork). */
  get installed() {
    return state.installed;
  },
  forgetInstalled() {
    state.installed = null;
  },

  /** Whether a check makes sense here at all (fork addition). */
  get checkable() {
    return !managed;
  },

  /** "Check for updates" in Settings (fork addition). Asks GitHub now rather
   * than waiting for the daily tick, and offers even a version the user once
   * dismissed — asking is changing their mind. An offer lands in the same
   * sidebar banner the automatic check uses. */
  async checkManually(): Promise<"available" | "current" | "failed"> {
    if (managed) return "current";
    if (state.status !== "idle" && state.status !== "error") return "available";
    try {
      const found = await offered();
      lastCheck = Date.now();
      void api.setSetting("update_last_check", String(lastCheck)).catch(() => {});
      if (!found) return "current";
      update = found;
      state.version = found.version;
      state.status = "available";
      void download(true);
      if (dismissed === found.version) {
        dismissed = "";
        void api.setSetting("update_dismissed", "").catch(() => {});
      }
      return "available";
    } catch {
      return "failed";
    }
  },

  /** "×": never offer this version again; a newer release shows up anew. */
  dismiss() {
    if (!state.version) return;
    dismissed = state.version;
    void api.setSetting("update_dismissed", dismissed).catch(() => {});
    void update?.close();
    update = null;
    state.version = null;
    state.status = "idle";
  },
};
