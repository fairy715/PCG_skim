<script lang="ts">
  import { api, errorCode, errorMessage } from "../lib/api";
  import { t } from "../lib/i18n/index.svelte";
  import type { AttachmentMeta } from "../lib/types";

  let { attachments }: { attachments: AttachmentMeta[] } = $props();

  // Fork: programs and scripts are not opened from mail (the core refuses);
  // say why under the chip instead of failing silently.
  // Likewise for a file that never made it onto this computer.
  let problem = $state("");

  // Fork: several at once, into one folder.
  let savedAll = $state("");
  async function saveAll() {
    savedAll = "";
    await attempt(async () => {
      const all = await api.saveAttachments(attachments.map((a) => a.id));
      if (!all) return;
      savedAll = t("reading.saved_all", { n: all.saved, folder: all.folder });
      if (all.missing.length > 0) savedAll += ` ${t("reading.saved_all_missing", { files: all.missing.join(", ") })}`;
    });
  }

  async function attempt(action: () => Promise<unknown>) {
    problem = "";
    try {
      await action();
    } catch (e) {
      const code = errorCode(e);
      if (code === "attachment_blocked") problem = t("reading.attachment_blocked");
      else if (code === "attachment_missing") problem = t("reading.attachment_missing");
      // Saved over a file that is open elsewhere, or where nothing may be
      // written: the old file would pass for the new one.
      else problem = t("reading.attachment_failed", { error: errorMessage(e) });
    }
  }

  function formatSize(bytes: number): string {
    if (bytes < 1024) return `${bytes} B`;
    if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(0)} KB`;
    return `${(bytes / 1024 / 1024).toFixed(1)} MB`;
  }
</script>

<div class="chips">
  <div class="microlabel head">
    {t("reading.attachments")}
    {#if attachments.length > 1}
      <button class="save-all" onclick={() => void saveAll()}>{t("reading.save_all")}</button>
    {/if}
  </div>
  <div class="row">
    {#each attachments as a (a.id)}
      <div class="chip">
        <button class="name" onclick={() => void attempt(() => api.openAttachment(a.id))} title={t("reading.open")}>
          <svg width="13" height="13" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.2">
            <path d="M10 2.5H4.5v11h7V6L10 2.5zM10 2.5V6h1.5" />
          </svg>
          {a.filename ?? "attachment"}
          <span class="size">{formatSize(a.size)}</span>
        </button>
        <button class="save" onclick={() => void attempt(() => api.saveAttachment(a.id))} title={t("reading.save")}>
          <svg width="13" height="13" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.2">
            <path d="M8 2v8m0 0L5 7m3 3l3-3M3 12v2h10v-2" />
          </svg>
        </button>
      </div>
    {/each}
  </div>
  {#if savedAll}
    <div class="blocked">{savedAll}</div>
  {/if}
  {#if problem}
    <div class="blocked">{problem}</div>
  {/if}
</div>

<style>
  .chips {
    margin-top: 16px;
  }
  .head {
    display: flex;
    align-items: baseline;
    gap: 12px;
  }
  .save-all {
    font: inherit;
    color: var(--text-dim);
    text-decoration: underline;
    text-underline-offset: 3px;
  }
  .save-all:hover {
    color: var(--text);
  }
  .blocked {
    margin-top: 8px;
    font-size: 12px;
    color: var(--text-faint);
  }
  .row {
    display: flex;
    flex-wrap: wrap;
    gap: 8px;
    margin-top: 8px;
  }
  .chip {
    display: flex;
    align-items: center;
    border: 1px solid var(--hairline-strong);
    border-radius: var(--radius-s);
    overflow: hidden;
  }
  .name {
    display: flex;
    align-items: center;
    gap: 7px;
    padding: 7px 10px;
    font-size: 12.5px;
    color: var(--text);
  }
  .name:hover {
    background: var(--hover);
  }
  .size {
    color: var(--text-faint);
    font-family: var(--font-mono);
    font-size: 10.5px;
  }
  .save {
    padding: 7px 9px;
    border-left: 1px solid var(--hairline);
    color: var(--text-dim);
    display: grid;
    place-items: center;
  }
  .save:hover {
    background: var(--hover);
    color: var(--text);
  }
</style>
