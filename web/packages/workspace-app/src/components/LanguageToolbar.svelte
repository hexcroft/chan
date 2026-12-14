<script lang="ts">
  import ChevronLeft from "@lucide/svelte/icons/chevron-left";
  import ChevronRight from "@lucide/svelte/icons/chevron-right";
  import X from "@lucide/svelte/icons/x";
  import { LANGUAGE_PAGE } from "../graph/languageTree";
  import type { LanguageView } from "../graph/languageView.svelte";

  let { view, onClose }: { view: LanguageView; onClose: () => void } = $props();
  const files = $derived(view.directory !== null);
  const fileCount = $derived(files ? view.count : view.detail?.files ?? 0);
  const dir = $derived(view.focused?.kind === "folder" ? view.focused.path : "");
</script>

<div class="language-tools" role="group" aria-label="Language view">
  {#if view.detail}
    <strong>{view.detail.language}</strong>
    <button
      type="button"
      aria-pressed={!files}
      onclick={() => view.show(null)}
    >Directories</button>
    <button
      type="button"
      aria-pressed={files}
      onclick={() => view.show(dir)}
      title={dir ? `Matching files under ${dir}` : "All matching files"}
    >Files</button>
    {#if !files}
      <select
        aria-label="Size directories by"
        value={view.metric}
        onchange={(e) => {
          view.metric = e.currentTarget.value === "code" ? "code" : "files";
          view.show(null);
        }}
      >
        <option value="files">Files per directory</option>
        <option value="code">Code lines per directory</option>
      </select>
    {:else if view.directory}
      <span class="path" title={view.directory}>{view.directory}/</span>
      <button type="button" onclick={() => view.show("")}>All files</button>
    {/if}
    {#if view.more || view.offset}
      <button
        type="button" aria-label="Previous page" disabled={!view.offset || view.loading}
        onclick={() => view.show(view.directory, Math.max(0, view.offset - LANGUAGE_PAGE))}
      ><ChevronLeft size={14} /></button>
      {#if view.count}
        <span>{view.offset + 1}–{view.offset + view.count}{!files ? " of " + view.detail.directories.length : ""}</span>
      {/if}
      <button
        type="button" aria-label="Next page" disabled={!view.more || view.loading}
        onclick={() => view.show(view.directory, view.offset + view.count)}
      ><ChevronRight size={14} /></button>
    {:else if !view.loading && !view.error}
      <span>
        {fileCount.toLocaleString()} {fileCount === 1 ? "file" : "files"}
        {#if !files} · {view.detail.code.toLocaleString()} SLOC{/if}
      </span>
    {/if}
  {/if}
  {#if view.error}<span role="status">{view.error}</span>{/if}
  <button type="button" aria-label="Leave language view" title="Show workspace graph" onclick={onClose}>
    <X size={14} />
  </button>
</div>

<style>
  .language-tools {
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    flex: none;
    gap: 6px;
    padding: 6px 10px;
    border-bottom: 1px solid var(--border);
    color: var(--text-secondary);
    font-size: 12px;
    font-variant-numeric: tabular-nums;
  }
  .path, strong {
    overflow: hidden;
    max-width: 28ch;
    white-space: nowrap;
    text-overflow: ellipsis;
  }
  strong {
    color: var(--text);
    margin-right: 4px;
  }
  button, select {
    display: inline-flex;
    align-items: center;
    padding: 0 7px;
    height: 28px;
    color: var(--text);
    font: inherit;
    cursor: pointer;
    background: var(--bg-card);
    border: 1px solid var(--border);
    border-radius: 5px;
  }
  button[aria-pressed="true"] {
    color: var(--link);
    border-color: currentColor;
  }
  button:disabled {
    opacity: 0.5;
    cursor: default;
  }
  button:enabled:hover {
    background: var(--hover-bg);
  }
</style>
