<script lang="ts">
  // The way back from a backup (fork addition): on a new computer's first
  // screen, and in Settings. Pick where it is, pick which, and the app starts
  // again with it.
  import { api, backupError, type FoundBackup } from "../lib/api";
  import { dayOf } from "../lib/dates";
  import { t } from "../lib/i18n/index.svelte";
  import { backup } from "../lib/stores/backup.svelte";

  let { replaces = false, label }: {
    /** There is a mailbox here already, which the backup takes the place of. */
    replaces?: boolean;
    label: string;
  } = $props();

  let found = $state<FoundBackup[] | null>(null);
  let which = $state(0);
  let at = $state(0);
  let busy = $state(false);
  let error = $state("");

  const time = (unix: number) => dayOf(unix, { hour: "2-digit", minute: "2-digit" });

  function choose(index: number) {
    which = index;
    at = found?.[index]?.times[0] ?? 0;
  }

  async function look() {
    error = "";
    try {
      const list = await api.findBackups();
      if (!list) return;
      if (list.length === 0) error = t("backup.none_found");
      found = list.length > 0 ? list : null;
      choose(0);
    } catch (e) {
      error = backupError(e);
    }
  }

  async function restore() {
    if (!found || busy) return;
    busy = true;
    error = "";
    try {
      // The app starts again: this does not come back unless it failed.
      await api.restoreBackup(found[which].path, at);
    } catch (e) {
      busy = false;
      error = backupError(e);
    }
  }
</script>

<div class="restore">
  {#if !found}
    <button class="link" onclick={() => void look()}>{label}</button>
  {:else if busy}
    <div class="row">
      <span class="grow" role="status">{t("backup.restoring", { n: backup.status?.percent ?? 0 })}</span>
      <button class="link" onclick={() => void api.stopBackup()}>{t("backup.stop")}</button>
    </div>
  {:else}
    {#if found.length > 1}
      <select value={which} onchange={(e) => choose(Number(e.currentTarget.value))} aria-label={t("backup.whose")}>
        {#each found as f, i (f.path)}
          <option value={i}>{f.accounts[0] ?? f.user} · {f.computer}</option>
        {/each}
      </select>
    {:else}
      <div class="who">{found[0].accounts.join("、") || found[0].user} · {found[0].computer}</div>
    {/if}
    <select bind:value={at} aria-label={t("backup.when")}>
      {#each found[which].times as when (when)}
        <option value={when}>{time(when)}</option>
      {/each}
    </select>
    <p class="note">{t(replaces ? "backup.restore_replaces" : "backup.restore_note")}</p>
    <div class="row">
      <button class="go" onclick={() => void restore()}>{t("backup.restore")}</button>
      <button class="link" onclick={() => ((found = null), (error = ""))}>{t("settings.cancel")}</button>
    </div>
  {/if}
  {#if error}<div class="error" role="alert">{error}</div>{/if}
</div>

<style>
  .restore {
    display: flex;
    flex-direction: column;
    align-items: flex-start;
    gap: 8px;
    font-size: 13px;
  }
  .row {
    display: flex;
    align-items: center;
    gap: 12px;
  }
  .who {
    overflow-wrap: anywhere;
  }
  select {
    max-width: 100%;
    padding: 6px 8px;
    font: inherit;
    color: var(--text);
    background: var(--surface);
    border: 1px solid var(--hairline-strong);
    border-radius: var(--radius-s);
  }
  .note {
    color: var(--text-dim);
    line-height: 1.5;
  }
  .link {
    color: var(--text-dim);
    text-decoration: underline;
    text-underline-offset: 3px;
  }
  .link:hover {
    color: var(--text);
  }
  .go {
    padding: 7px 14px;
    font-weight: 600;
    color: var(--surface);
    background: var(--text);
    border-radius: var(--radius-s);
  }
  .error {
    color: var(--danger);
    line-height: 1.5;
  }
</style>
