<script lang="ts">
  // The automatic backup (fork addition): one folder to pick, and how it went.
  // When, how many are kept, and what is in it is not the user's to work out.
  import { api, backupError, backupErrorText, isNas } from "../../lib/api";
  import { dayOf } from "../../lib/dates";
  import { t } from "../../lib/i18n/index.svelte";
  import { backup } from "../../lib/stores/backup.svelte";
  import NasForm from "../NasForm.svelte";
  import RestoreBackup from "../RestoreBackup.svelte";

  let { restorable }: {
    /** There is mail here already. */
    restorable: boolean;
  } = $props();

  backup.init();
  const s = $derived(backup.status);
  // What is not in the status: a folder that cannot be used, for one.
  let error = $state("");
  const nas = $derived(isNas(s?.dir));
  let asked = $state(false);
  // A password that is no longer right is the user's to type: nothing else
  // helps.
  const signIn = $derived(asked || (nas && s?.error === "backup_login" && !s.running));

  async function act(what: () => Promise<unknown>, onNas = nas) {
    error = "";
    try {
      await what();
    } catch (e) {
      error = backupError(e, false, onNas);
    }
    await backup.refresh();
    // One that is, is said once, and for as long as it holds.
    if (error === backupErrorText(backup.status?.error ?? "", nas)) error = "";
  }
</script>

<div class="card">
  <div class="head">
    <div class="text">
      <div class="name">{t("backup.title")}</div>
      {#if s?.dir}
        <div class="dir" title={s.dir}>{s.dir}</div>
        <div class="line" role="status">
          {#if s.running && !s.restoring}
            {s.stopping ? t("backup.stopping") : t("backup.running", { n: s.percent })}
          {:else if s.last}
            {t("backup.last", { time: dayOf(s.last, { hour: "2-digit", minute: "2-digit" }) })}
            {#if s.missing > 0}<br />{t("backup.missing", { n: s.missing })}{/if}
          {:else if !s.error}
            {t("backup.never")}
          {/if}
        </div>
      {:else}
        <div class="hint">{t("backup.hint")}</div>
      {/if}
    </div>
    <div class="acts">
      {#if s?.restoring}
        <!-- One thing at a time. -->
      {:else if s?.dir}
        {#if s.stopping && s.running}
          <!-- On its way. -->
        {:else if s.running}
          <button class="ghost" onclick={() => void act(api.stopBackup)}>{t("backup.stop")}</button>
        {:else}
          <button class="ghost" onclick={() => void act(api.backupNow)}>{t("backup.now")}</button>
        {/if}
      {:else}
        <button class="ghost" onclick={() => void act(() => api.chooseBackupFolder(), false)}>{t("backup.choose")}</button>
        {#if !signIn}
          <button class="ghost" onclick={() => (asked = true)}>{t("backup.nas")}</button>
        {/if}
      {/if}
    </div>
  </div>
  {#if s?.dir && s.sameDisk}
    <div class="warn">{t("backup.same_disk")}</div>
  {/if}
  {#if error || (s?.dir && s.error && !s.running)}
    <div class="warn" role="alert">{error || backupErrorText(s?.error ?? "", nas)}</div>
  {/if}
  {#if signIn && !s?.restoring}
    <NasForm
      address={nas ? (s?.dir ?? "") : ""}
      user={s?.user ?? ""}
      go={(to) =>
        act(async () => {
          await api.chooseBackupFolder(to);
          asked = false;
        }, true)}
      cancel={asked ? () => {
          asked = false;
          error = "";
        } : undefined}
    />
  {/if}
  <div class="more">
    {#if s?.dir && !s.restoring}
      <button class="link" onclick={() => void act(() => api.chooseBackupFolder(), false)}>{t("backup.change")}</button>
      {#if !signIn}
        <button class="link" onclick={() => (asked = true)}>{t(nas ? "backup.nas_change" : "backup.nas_move")}</button>
      {/if}
      <button class="link" onclick={() => void act(api.turnBackupOff)}>{t("backup.off")}</button>
    {/if}
    {#if restorable && !asked}
      <RestoreBackup replaces label={t("backup.restore_from")} />
    {/if}
  </div>
</div>

<style>
  .card {
    border: 1px solid var(--hairline-strong);
    border-radius: var(--radius-m);
    padding: 14px 18px;
    display: flex;
    flex-direction: column;
    gap: 10px;
  }
  .acts {
    display: flex;
    flex-wrap: wrap;
    justify-content: flex-end;
    gap: 8px;
  }
  .head {
    display: flex;
    align-items: flex-start;
    gap: 16px;
  }
  .text {
    flex: 1;
    min-width: 0;
    display: flex;
    flex-direction: column;
    gap: 3px;
  }
  .name {
    font-size: 13.5px;
    font-weight: 600;
  }
  .hint,
  .line {
    font-size: 12.5px;
    color: var(--text-dim);
    line-height: 1.5;
  }
  .dir {
    font-size: 12.5px;
    overflow-wrap: anywhere;
    user-select: text;
  }
  .ghost {
    padding: 6px 12px;
    border-radius: var(--radius-s);
    border: 1px solid var(--hairline-strong);
    font-size: 12.5px;
    color: var(--text-dim);
    white-space: nowrap;
  }
  .ghost:hover {
    background: var(--hover);
    color: var(--text);
  }
  .warn {
    color: var(--danger);
    font-size: 12.5px;
    line-height: 1.45;
  }
  .more {
    display: flex;
    flex-wrap: wrap;
    align-items: flex-start;
    gap: 6px 18px;
  }
  .link {
    font-size: 13px;
    color: var(--text-dim);
    text-decoration: underline;
    text-underline-offset: 3px;
  }
  .link:hover {
    color: var(--text);
  }
</style>
