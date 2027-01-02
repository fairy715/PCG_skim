<script lang="ts">
  // Root for message windows (double-click a row in the list): one
  // conversation, read and answered on its own — on a second screen, or side
  // by side with the inbox. The reading pane is the same one the main window
  // shows; acting on the mail goes through the same op queue, and the main
  // list follows by the usual `mail:updated` event. Archiving, deleting or
  // moving the mail closes the window, since there is nothing left to read.
  import FolderPicker from "./components/FolderPicker.svelte";
  import ReadingPane from "./components/ReadingPane.svelte";
  import WindowControls from "./components/WindowControls.svelte";
  import { api } from "./lib/api";
  import { setLocale } from "./lib/i18n/index.svelte";
  import { ai } from "./lib/stores/ai.svelte";
  import { mail } from "./lib/stores/mail.svelte";
  import { ui } from "./lib/stores/ui.svelte";

  let {
    folderId,
    threadId,
    messageId,
  }: { folderId: number; threadId: number; messageId: number | null } = $props();
  let ready = $state(false);
  let failed = $state(false);

  $effect(() => {
    void (async () => {
      let grouped = true;
      try {
        const settings = await api.getSettings();
        if (settings.locale) await setLocale(settings.locale as never);
        ui.hydrate(settings.theme);
        ui.hydrateZoom(settings.zoom);
        grouped = settings.group_threads !== "off";
      } catch {
        // best effort
      }
      void ai.refresh();
      try {
        await mail.openStandalone(folderId, threadId, messageId, grouped && messageId === null);
        ready = true;
      } catch {
        failed = true;
      }
    })();
  });

  // The mail left this window (archived, deleted, moved, reported): close it.
  $effect(() => {
    if (ready && mail.selectedThreadId === null) void close();
  });

  async function close() {
    const { getCurrentWindow } = await import("@tauri-apps/api/window");
    await getCurrentWindow().close();
  }
</script>

<div class="window">
  <WindowControls title={mail.selectedThread?.subject ?? ""} />
  {#if ready}
    <div class="pane">
      <ReadingPane standalone />
    </div>
    <FolderPicker />
  {:else if failed}
    <div class="gone">—</div>
  {/if}
</div>

<style>
  .window {
    height: 100vh;
    display: flex;
    flex-direction: column;
    background: var(--bg);
    color: var(--text);
  }
  .pane {
    flex: 1;
    min-height: 0;
    display: flex;
    flex-direction: column;
  }
  .gone {
    margin: auto;
    color: var(--text-faint);
  }
</style>
