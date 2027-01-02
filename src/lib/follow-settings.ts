import { setLocale } from "./i18n/index.svelte";
import { ui } from "./stores/ui.svelte";

/** What is changed in one window holds in all that are open: a letter, a draft
 *  or a chat in a window of its own follows at once, not when it is opened
 *  again. The window the change was made in has it already — to take it from
 *  here as well would set it back while Ctrl + is being pressed. */
export async function followSettings(): Promise<void> {
  const { listen } = await import("@tauri-apps/api/event");
  const { getCurrentWindow } = await import("@tauri-apps/api/window");
  const here = getCurrentWindow().label;
  await listen<{ from: string; key: string; value: string }>("setting:changed", ({ payload }) => {
    if (payload.from === here) return;
    if (payload.key === "locale") void setLocale(payload.value as never).catch(() => {});
    else if (payload.key === "theme") ui.hydrate(payload.value);
    else if (payload.key === "zoom") ui.hydrateZoom(payload.value);
  });
}
