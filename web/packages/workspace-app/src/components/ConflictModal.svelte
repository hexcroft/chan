<script lang="ts">
  // A retained disk conflict and a classic refusal replace different text. Keep their explanations tied to those existing actions.
  import {
    conflictDialog,
    dismissConflict,
    reloadConflictedTab,
    overwriteConflictedTab,
    DOC_DISK_CONFLICT_BODY,
  } from "../state/tabs.svelte";
  import ModalShell from "./ModalShell.svelte";

  const disk = $derived(conflictDialog.diskConflicted);

  function onReload(): void { void reloadConflictedTab(); }
  function onOverwrite(): void { void overwriteConflictedTab(); }
</script>

{#if conflictDialog.open}
  <ModalShell labelledby="conflict-title" onClose={dismissConflict} minWidth="380px">
    <div id="conflict-title" class="title">{disk ? "Choose the live document or the disk file" : "The file changed before your save"}</div>
    <div class="body">
      <p><code>{conflictDialog.path}</code></p>
      {#if disk}
        <p>{DOC_DISK_CONFLICT_BODY}</p>
      {:else}
        <p>The server refused this save because the file changed. Reload replaces this tab with the file text the server returns. Overwrite retries this tab's text and replaces other people's changes if the file has not changed again. Decide later closes this dialog without changing either text.</p>
      {/if}
    </div>
    <div class="actions">
      <button class="cancel" onclick={dismissConflict}>Decide later</button>
      <button class="overwrite" onclick={onOverwrite}>{disk ? "Overwrite disk (revert external edits)" : "Overwrite file (revert others' edits)"}</button>
      <button class="reload" onclick={onReload}>{disk ? "Use disk text (replace everyone's live edits)" : "Reload file (discard this tab's edits)"}</button>
    </div>
  </ModalShell>
{/if}

<style>
  .title {
    font-size: 16px;
    font-weight: 600;
    color: var(--text-heading);
  }
  .body p { margin: 0 0 0.4rem; font-size: 14px; }
  .body code {
    background: var(--code-bg);
    padding: 1px 5px;
    border-radius: 3px;
    font-family: ui-monospace, monospace;
    font-size: 13px;
  }
  .actions {
    display: flex;
    justify-content: flex-end;
    gap: 0.4rem;
  }
  .actions button {
    padding: 0.35rem 0.85rem;
    border-radius: 4px;
    border: 1px solid var(--btn-border);
    background: var(--btn-bg);
    color: var(--text);
    cursor: pointer;
    font: inherit;
  }
  .actions button:hover { border-color: var(--btn-hover); }
  /* Keep the replacement action visible and the overwrite action neutral. */
  .actions .reload {
    background: var(--link);
    border-color: var(--link);
    color: #fff;
  }
</style>
