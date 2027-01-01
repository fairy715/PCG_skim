<script lang="ts">
  // Next to the sender, like the others: the headers of the message, to send
  // to IT when a mail is late or is not from whom it says (fork addition).
  import { api } from "../lib/api";
  import { copyText } from "../lib/clipboard";
  import { t } from "../lib/i18n/index.svelte";

  let { messageId }: { messageId: number } = $props();

  let justCopied = $state(false);
  let timer: number | undefined;

  async function onClick(e: MouseEvent) {
    e.stopPropagation();
    e.preventDefault();
    const headers = await api.messageHeaders(messageId).catch(() => null);
    if (headers === null || !(await copyText(headers))) return;
    justCopied = true;
    if (timer !== undefined) clearTimeout(timer);
    timer = window.setTimeout(() => {
      justCopied = false;
      timer = undefined;
    }, 1200);
  }

  const label = $derived(justCopied ? t("reading.copied") : t("reading.copy_headers"));
</script>

<button
  type="button"
  class="copy-btn"
  class:copied={justCopied}
  aria-label={label}
  title={label}
  onclick={onClick}
>
  {#if justCopied}
    <!-- Checkmark: brief confirmation. -->
    <svg width="13" height="13" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
      <path d="M3.5 8.5l3 3 6-6" />
    </svg>
  {:else}
    <!-- A page of lines. -->
    <svg width="13" height="13" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.3" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
      <path d="M3.5 2.5h9v11h-9zM5.8 5.5h4.4M5.8 8h4.4M5.8 10.5h2.4" />
    </svg>
  {/if}
</button>

<style>
  .copy-btn {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    width: 20px;
    height: 20px;
    padding: 0;
    margin-left: 4px;
    border: none;
    background: transparent;
    color: var(--text-faint);
    border-radius: var(--radius-s);
    cursor: pointer;
    opacity: 0;
    transition:
      opacity 0.08s,
      color 0.08s,
      background 0.08s;
    vertical-align: middle;
    flex-shrink: 0;
  }
  :global(.copy-host:hover) > .copy-btn,
  :global(.copy-host) > .copy-btn:focus-visible,
  :global(.copy-host:hover) .copy-btn,
  :global(.copy-host) .copy-btn:focus-visible,
  .copy-btn.copied {
    opacity: 1;
  }
  .copy-btn:hover {
    color: var(--text-dim);
    background: var(--hover);
  }
  .copy-btn.copied {
    color: var(--text);
  }

  @media (prefers-reduced-motion: reduce) {
    .copy-btn {
      transition: none;
    }
  }
</style>
