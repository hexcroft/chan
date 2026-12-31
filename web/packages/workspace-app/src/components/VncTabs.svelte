<script lang="ts">
  // Every VNC tab the layout holds, drawn once and keyed by tab id above the
  // pane tree, so restructuring panes or dragging a VNC tab across panes and
  // sides never drops its RFB WebSocket or framebuffer. Mirrors Terminals.svelte.
  import { activeLayout, closeTab, paneMode, tabLabel } from "../state/tabs.svelte";
  import { dockVnc, vncDocked, vncPlacements } from "../state/vncDock.svelte";
  import FailureCard from "./FailureCard.svelte";
  import VncTab from "./VncTab.svelte";

  const placements = $derived(vncPlacements(activeLayout(), paneMode.active));
  const ids = $derived(placements.map((placement) => placement.tab.id));
  const placementById = $derived(
    new Map(placements.map((placement) => [placement.tab.id, placement])),
  );
</script>

<div class="vnc-tabs" hidden>
  {#each ids as id (id)}
    <div>
      <div class="vnc-dock" {@attach dockVnc(id, () => placementById.get(id)?.paneId)}>
        {#if vncDocked(id)}
          {@const placed = placementById.get(id)}
          {@const tab = placed?.tab}
          {@const paneId = placed?.paneId ?? ""}
          {@const side = placed?.side ?? "a"}
          {@const active = placed?.active ?? false}
          {@const focused = placed?.focused ?? false}
          {#if tab}
            <svelte:boundary>
              <VncTab {tab} {paneId} {side} {active} {focused} />
              {#snippet failed(error, reset)}
                <div class="tab-failed" class:offscreen={!active}>
                  <FailureCard
                    title="This tab could not be drawn."
                    {error}
                    hint="The pane's other tabs still work, and so does every other pane."
                    onRetry={reset}
                    closeLabel={tabLabel(tab)}
                    onClose={() => void closeTab(paneId, tab.id)}
                  />
                </div>
              {/snippet}
            </svelte:boundary>
          {/if}
        {/if}
      </div>
    </div>
  {/each}
</div>

<style>
  /* Docked in a pane's layer, the dock adds no box: the VNC tab positions
     against the pane body as the pane's own tab bodies do. */
  .vnc-dock {
    display: contents;
  }

  .tab-failed {
    flex: 1;
    display: flex;
    min-height: 0;
  }

  .tab-failed.offscreen {
    display: none;
  }
</style>
