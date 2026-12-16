<script lang="ts">
  // Fork: hover buttons beside a sender to carry on the conversation in a chat
  // app. Only what can work shows: Teams for a colleague, WhatsApp when the
  // address book has their phone, LINE as a share (it can't find people by
  // address). Shaped after CopyAffordance, which it sits next to.
  import { openUrl } from "@tauri-apps/plugin-opener";
  import { api } from "../lib/api";
  import { lineShareUrl, teamsUrl, whatsappUrl } from "../lib/chatLinks";
  import { t } from "../lib/i18n/index.svelte";
  import { mail } from "../lib/stores/mail.svelte";

  interface Props {
    email: string;
    subject: string;
  }
  let { email, subject }: Props = $props();

  const teams = $derived(
    teamsUrl(
      email,
      mail.accounts.map((a) => a.email),
    ),
  );
  let phone = $state<string | null>(null);
  $effect(() => {
    const addr = email;
    phone = null;
    api
      .contactPhone(addr)
      .then((p) => {
        if (addr === email) phone = p;
      })
      .catch(() => {});
  });
  const whatsapp = $derived(whatsappUrl(phone, email));

  function go(e: MouseEvent, url: string) {
    // Don't let the click fall through to a parent that collapses the message.
    e.stopPropagation();
    e.preventDefault();
    void openUrl(url);
  }
</script>

{#if teams}
  <button
    type="button"
    class="copy-btn teams"
    aria-label={t("chat.teams")}
    title={t("chat.teams")}
    onclick={(e) => go(e, teams)}
  >
    <!-- Two speech bubbles: chat with this person. -->
    <svg width="13" height="13" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linejoin="round" aria-hidden="true">
      <path d="M2 3.5h8a1 1 0 0 1 1 1v4a1 1 0 0 1-1 1H5.5L3 11.5v-2H2a1 1 0 0 1-1-1v-4a1 1 0 0 1 1-1z" />
      <path d="M13 6.5h1a1 1 0 0 1 1 1v4a1 1 0 0 1-1 1h-1v2l-2.5-2H8" />
    </svg>
  </button>
{/if}
{#if whatsapp}
  <button
    type="button"
    class="copy-btn whatsapp"
    aria-label={t("chat.whatsapp")}
    title={t("chat.whatsapp")}
    onclick={(e) => go(e, whatsapp)}
  >
    <!-- A phone handset in a bubble. -->
    <svg width="13" height="13" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.3" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
      <path d="M8 1.5a6.5 6.5 0 0 0-5.6 9.8L1.5 14.5l3.3-.9A6.5 6.5 0 1 0 8 1.5z" />
      <path d="M6 5.2c.3-.3.7-.3.9 0l.5.9c.1.3 0 .6-.2.8l-.3.3c.4.9 1.1 1.6 2 2l.3-.3c.2-.2.5-.3.8-.2l.9.5c.3.2.3.6 0 .9-.6.6-1.5.7-2.3.3A6 6 0 0 1 5.7 7.5c-.4-.8-.3-1.7.3-2.3z" />
    </svg>
  </button>
{/if}
<button
  type="button"
  class="copy-btn line"
  aria-label={t("chat.line")}
  title={t("chat.line")}
  onclick={(e) => go(e, lineShareUrl(subject))}
>
  <!-- An arrow leaving a box: share. -->
  <svg width="13" height="13" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
    <path d="M8 10V2M5 4.5 8 1.5l3 3" />
    <path d="M4 7H3v7h10V7h-1" />
  </svg>
</button>

<style>
  .copy-btn {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    width: 20px;
    height: 20px;
    padding: 0;
    margin-left: 2px;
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
  :global(.copy-host) > .copy-btn:focus-visible {
    opacity: 1;
  }
  .copy-btn:hover {
    color: var(--text-dim);
    background: var(--hover);
  }

  @media (prefers-reduced-motion: reduce) {
    .copy-btn {
      transition: none;
    }
  }
</style>
