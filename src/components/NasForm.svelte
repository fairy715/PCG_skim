<script lang="ts">
  // Where on a NAS the backups are, and who signs in (fork addition). The
  // address is IT's to give; nothing else about it is the user's to know.
  import { untrack } from "svelte";
  import type { BackupNas } from "../lib/api";
  import { t } from "../lib/i18n/index.svelte";

  let { address = "", user = "", go, cancel }: {
    /** As it was given before. */
    address?: string;
    user?: string;
    go: (nas: BackupNas) => Promise<void>;
    cancel?: () => void;
  } = $props();

  let nas = $state(untrack(() => ({ address, user, password: "" })));
  let busy = $state(false);
  const whole = $derived(!!nas.address.trim() && !!nas.user.trim() && !!nas.password);

  async function submit(e: SubmitEvent) {
    e.preventDefault();
    if (!whole || busy) return;
    busy = true;
    try {
      await go({ ...nas });
    } finally {
      busy = false;
    }
  }
</script>

<form onsubmit={submit}>
  <label>
    <span>{t("backup.nas_address")}</span>
    <input bind:value={nas.address} placeholder="https://nas.example.com:5006/home" spellcheck="false" autocomplete="off" />
  </label>
  <label>
    <span>{t("backup.nas_user")}</span>
    <input bind:value={nas.user} spellcheck="false" autocomplete="off" />
  </label>
  <label>
    <span>{t("backup.nas_password")}</span>
    <input type="password" bind:value={nas.password} autocomplete="off" />
  </label>
  <div class="row">
    <button class="go" disabled={!whole || busy}>{t(busy ? "backup.nas_connecting" : "backup.nas_connect")}</button>
    {#if cancel && !busy}
      <button type="button" class="link" onclick={cancel}>{t("settings.cancel")}</button>
    {/if}
  </div>
</form>

<style>
  form {
    display: flex;
    flex-direction: column;
    gap: 8px;
    width: 100%;
    max-width: 420px;
    font-size: 13px;
  }
  label {
    display: flex;
    flex-direction: column;
    gap: 3px;
    color: var(--text-dim);
    font-size: 12.5px;
  }
  input {
    padding: 6px 8px;
    font-size: 13px;
    color: var(--text);
    background: var(--surface);
    border: 1px solid var(--hairline-strong);
    border-radius: var(--radius-s);
  }
  .row {
    display: flex;
    align-items: center;
    gap: 12px;
  }
  .go {
    padding: 7px 14px;
    font-weight: 600;
    color: var(--surface);
    background: var(--text);
    border-radius: var(--radius-s);
  }
  .go:disabled {
    opacity: 0.5;
  }
  .link {
    color: var(--text-dim);
    text-decoration: underline;
    text-underline-offset: 3px;
  }
  .link:hover {
    color: var(--text);
  }
</style>
