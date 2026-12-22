<script lang="ts" module>
  import { SvelteSet } from "svelte/reactivity";
  // Per window, by answer and folder: a card the user already confirmed must
  // not offer the button again when the chat re-renders or reopens.
  const doneKeys = new SvelteSet<string>();
</script>

<script lang="ts">
  // Fork: moves the mailbox chat suggested. The AI only proposes; nothing
  // moves until the user presses the button, which files the mail through the
  // ordinary op queue like a drag onto the folder would.
  import { api, type MoveProposal } from "../lib/api";
  import { t } from "../lib/i18n/index.svelte";

  interface Props {
    moves: MoveProposal[];
    /** Names this answer, so a done card stays done across re-renders. */
    key: string;
  }
  let { moves, key }: Props = $props();

  let failed = $state<Record<string, boolean>>({});

  /** One card per destination: a folder that is there by its id, one still to
   *  be created by its name. */
  function cardKey(m: MoveProposal): string {
    return m.folderId === null ? `new:${m.accountId}:${m.folderName.toLowerCase()}` : `${m.folderId}`;
  }

  function isDone(m: MoveProposal): boolean {
    return doneKeys.has(`${key}:${cardKey(m)}`);
  }

  async function confirm(m: MoveProposal) {
    const card = cardKey(m);
    doneKeys.add(`${key}:${card}`);
    failed[card] = false;
    try {
      // A folder the AI suggested creating is made here, on the user's click,
      // by the same single step the "move to…" menu's create row takes: the
      // folder and the move go together, and a folder of that name that is
      // already there (a retry, or the user made it meanwhile) is just used.
      if (m.folderId === null) await api.moveMessages(m.messageIds, null, m.folderName);
      else await api.moveMessages(m.messageIds, m.folderId);
    } catch {
      doneKeys.delete(`${key}:${card}`);
      failed[card] = true;
    }
  }
</script>

<div class="moves">
  {#each moves as m (cardKey(m))}
    {@const fresh = m.folderId === null}
    <div class="move" class:done={isDone(m)}>
      <span class="icon" aria-hidden="true">
        <svg viewBox="0 0 16 16" width="14" height="14" fill="none" stroke="currentColor" stroke-width="1.4">
          <path d="M1.5 4.5a1 1 0 0 1 1-1h3.6l1.4 1.5h6a1 1 0 0 1 1 1v6.5a1 1 0 0 1-1 1h-11a1 1 0 0 1-1-1z" />
        </svg>
      </span>
      <span class="what">
        {#if isDone(m)}
          {t(fresh ? "ai.move.done_new" : "ai.move.done", { n: m.messageIds.length, folder: m.folderName })}
        {:else}
          {t(fresh ? "ai.move.suggest_new" : "ai.move.suggest", { n: m.messageIds.length, folder: m.folderName })}
          <span class="refs">{m.refs.map((r) => `[${r}]`).join(" ")}</span>
        {/if}
      </span>
      {#if !isDone(m)}
        <button class="go" onclick={() => confirm(m)}>
          {t(fresh ? "ai.move.confirm_new" : "ai.move.confirm")}
        </button>
      {/if}
      {#if failed[cardKey(m)]}
        <span class="err">{t("ai.move.failed")}</span>
      {/if}
    </div>
  {/each}
</div>

<style>
  .moves {
    display: flex;
    flex-direction: column;
    gap: 6px;
  }
  .move {
    display: flex;
    align-items: center;
    gap: 10px;
    padding: 9px 12px;
    border: 1px solid var(--accent-dim);
    border-radius: 10px;
    font-size: 13px;
    color: var(--text);
  }
  .move.done {
    border-color: var(--hairline-strong);
    color: var(--text-dim);
  }
  .icon {
    display: inline-flex;
    color: var(--accent);
    flex-shrink: 0;
  }
  .move.done .icon {
    color: var(--text-faint);
  }
  .what {
    flex: 1;
    min-width: 0;
  }
  .refs {
    font-family: var(--font-mono);
    font-size: 11px;
    color: var(--text-faint);
    margin-left: 4px;
  }
  .go {
    flex-shrink: 0;
    padding: 5px 12px;
    border-radius: 999px;
    background: var(--accent);
    color: var(--on-accent);
    font-size: 12px;
    font-weight: 600;
  }
  .go:hover {
    filter: brightness(1.08);
  }
  .err {
    font-size: 12px;
    color: var(--danger);
  }
</style>
