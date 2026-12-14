<script lang="ts">
  // Dashboard slides keep stable persisted ids; their display order starts
  // with Metrics. Hover, focus and hidden tabs pause the five-second rotation.

  import { onDestroy, onMount, untrack } from "svelte";
  import { api } from "../api/client";
  import { isTauriDesktop } from "../api/desktop";
  import { withTokenQuery } from "../api/transport";
  import { openExternalUrl } from "../editor/external_links";
  import type { BuildInfo } from "../api/types";
  import {
    workspace,
    currentPreferences,
    indexStatus,
    ui,
    openGraphForContact,
    openGraphForLanguage,
    revealPathInBrowser,
    openFsGraphForDirectory,
  } from "../state/store.svelte";
  import {
    DASHBOARD_SLOT_COUNT,
    DASHBOARD_SLOT_LABELS,
    DASHBOARD_SLOT_ORDER,
    DASHBOARD_METRICS_SLIDE,
    dashboardSlotEnabled,
    firstEnabledSlot,
    layout,
    nextEnabledSlot,
    openTerminalInPane,
    prevEnabledSlot,
  } from "../state/tabs.svelte";
  import { basename, parentDir } from "../state/format";
  import { directoryNodeId } from "../graph/canvasNodes";
  import { activityDirs, projectSpine, IndexSpine } from "../graph/indexingSpine";
  import { terminalFromHereTarget } from "../terminal/fromHere";
  import { indexingCache } from "../state/indexingStatus.svelte";
  import GraphCanvas from "./GraphCanvas.svelte";
  import Inspector from "./Inspector.svelte";
  import InspectorBody from "./InspectorBody.svelte";
  import MetricsSlide from "./MetricsSlide.svelte";
  import WorkspaceInfoBody from "./WorkspaceInfoBody.svelte";
  import ChevronLeft from "@lucide/svelte/icons/chevron-left";
  import ChevronRight from "@lucide/svelte/icons/chevron-right";
  import CodeXml from "@lucide/svelte/icons/code-xml";
  import Globe from "@lucide/svelte/icons/globe";
  import Pause from "@lucide/svelte/icons/pause";
  import Play from "@lucide/svelte/icons/play";


  // ---- About slide -------------------------------------------------------
  //
  // Sole home for the version + attribution surface. The embeddings /
  // hybrid-search controls live in Settings > This workspace, not here,
  // so the About card stays "what + who".

  let buildInfo = $state<BuildInfo | null>(null);

  function openAboutLink(event: MouseEvent & { currentTarget: HTMLAnchorElement }): void {
    if (event.defaultPrevented || event.button !== 0 || !isTauriDesktop()) return;
    // Cancel before the asynchronous handoff: older shells inject a second
    // anchor listener, while openExternalUrl owns the compatibility fallback.
    event.preventDefault();
    void openExternalUrl(event.currentTarget.href);
  }

  async function loadBuildInfo(): Promise<void> {
    try {
      buildInfo = await api.buildInfo();
    } catch {
      buildInfo = null;
    }
  }

  onMount(() => {
    void loadBuildInfo();
  });

  // The About slide's bottom pad is for a slide that scrolls (see
  // `.slide-overflows` in the styles), so the slide reads whether its body is
  // taller than the slide itself. The slide's box is the stage's whatever its
  // padding, so the pad it adds cannot change the answer.
  let aboutOverflows = $state(false);

  function watchOverflow(slide: HTMLElement): { destroy(): void } | undefined {
    const body = slide.querySelector<HTMLElement>(":scope > .slide-body");
    if (!body || typeof ResizeObserver === "undefined") return undefined;
    const measure = (): void => {
      aboutOverflows = body.offsetHeight > slide.clientHeight;
    };
    const observer = new ResizeObserver(measure);
    observer.observe(slide);
    observer.observe(body);
    measure();
    return { destroy: () => observer.disconnect() };
  }

  // ---- shared index status label (Search slide stub copy) --------------------

  const indexLabel = $derived.by<string | null>(() => {
    const s = indexStatus.value;
    if (!s) return null;
    if (s.state === "building") {
      if (s.total > 0) return `indexing ${s.current}/${s.total}`;
      return "indexing...";
    }
    if (s.state === "reindexing") return "reindexing...";
    if (s.state === "recovering") return "rebuilding search index...";
    if (s.state === "error") return "index error";
    return null;
  });

  // ---- Search slide (index 1) - indexing graph (read-only spine) ---------

  const empty = new IndexSpine();
  const viewport = {};
  let zoomFocus = $state<string | null>(null);
  let budget = $state(512);
  const indexingGraph = $derived.by(() => {
    void indexingCache.topology;
    return projectSpine(indexingCache.tree ?? empty, workspace.info?.label ?? "workspace",
      expandedIndexDirs, collapsedIndexDirs, zoomFocus, budget);
  });
  const directoryStates = $derived.by(() => {
    void indexingCache.coverage;
    const states = new Map<string, "pending" | "indexed" | "empty" | "unknown">();
    for (const node of indexingGraph.nodes) {
      if (node.kind !== "folder" || !node.path) continue;
      const row = indexingCache.tree?.rows.get(node.path);
      states.set(node.id, !indexingCache.revision || !row ? "unknown"
        : row.indexable_files === 0 ? "empty" : row.state);
    }
    return states;
  });
  const activeDirs = $derived(activityDirs(indexingCache.file, indexingGraph.ids));
  const selectedCoverage = $derived.by(() => {
    void indexingCache.coverage;
    if (!indexingCache.revision || selectedIndexPath === null) return null;
    return indexingCache.tree?.rows.get(selectedIndexPath);
  });
  const activity = $derived(indexingCache.activity === "idle" ? indexLabel
    : indexingCache.activity === "error" ? "index error" : indexingCache.activity);
  const hasOpenableNodes = $derived(indexingGraph.edges.some((e) => e.source !== "")
    || [...indexingGraph.folded].some((path) => path !== ""));
  const foldedCount = $derived.by(() => {
    void indexingCache.topology;
    return (indexingCache.tree?.rows.size ?? 0) - indexingGraph.nodes.length;
  });
  // Zoom spends more of the draw budget near the pointer. Explicit
  // collapses remain closed until the user opens them again.
  function zoomIndex(scale: number, id: string | null): void {
    if (!indexingCache.tree || indexingCache.tree.rows.size <= 512) return;
    const next = scale < 0.45 ? 512 : scale < 0.9 ? 1024 : scale < 1.8 ? 1800 : 3000;
    if (next === budget) return;
    const path = id?.startsWith("directory:") ? id.slice(10) : null;
    if (next > budget && path) zoomFocus = path;
    if (next === 512) zoomFocus = null;
    budget = next;
  }

  const indexingFocal = ["" as string];

  /// Clicks toggle the selected node so GraphCanvas surfaces the
  /// clicked node's label plus its 1-hop neighbours (siblings +
  /// parent + children), matching the main Graph tab's
  /// selection-labeling rule.
  ///
  /// Selection ALSO surfaces a directory inspector on the right
  /// side of the slide (same FileInfoBody the File Browser + Graph
  /// tab use for folder rows). Clicking the canvas background clears
  /// the selection and dismisses the inspector. Clicking the
  /// inspector's close affordance does the same.
  function onIndexingSelect(id: string | null): void {
    if (id !== null && selectedIndexId === null) settleDetails();
    selectedIndexId = id;
  }

  /// A click that opens Details may be the first of a double-click, and
  /// the panel lands where the canvas's right side was: over the node, for
  /// one clicked there. For the length of a double-click the panel is an
  /// overlay the pointer passes through, and the canvas keeps its width, so
  /// the second click reaches the node and not a control of the panel.
  /// After that the panel takes its room in the row. Details restored with
  /// a saved selection takes it at once, as no click opened it.
  const DETAILS_SETTLE_MS = 500;
  let detailsSettling = $state(false);
  let detailsSettled: number | undefined;

  function settleDetails(): void {
    detailsSettling = true;
    window.clearTimeout(detailsSettled);
    detailsSettled = window.setTimeout(() => {
      detailsSettling = false;
    }, DETAILS_SETTLE_MS);
  }

  onDestroy(() => window.clearTimeout(detailsSettled));

  let indexingFit = $state<{ nonce: number; ids: string[] } | null>(null);
  function toggleIndexingDirectory(): void {
    const path = selectedIndexPath;
    if (!path) return;
    const children = indexingCache.tree?.children.get(path);
    if (!children?.length) return;
    if (indexingGraph.folded.has(path)) {
      collapsedIndexDirs = collapsedIndexDirs.filter((p) => p !== path);
      expandedIndexDirs = [path, ...expandedIndexDirs.filter((p) => p !== path)];
      zoomFocus = path;
      indexingFit = {
        nonce: (indexingFit?.nonce ?? 0) + 1,
        ids: [path, parentDir(path), ...children.slice(0, budget)].map(directoryNodeId),
      };
    } else {
      expandedIndexDirs = expandedIndexDirs.filter((p) => p !== path);
      collapsedIndexDirs = [...collapsedIndexDirs, path];
      zoomFocus = null;
    }
  }

  /// Resolve the selected node id back to a workspace-relative
  /// path. `directoryNodeId(path)` is the canonical mapping that
  /// generates the ids fed to GraphCanvas; this is its inverse.
  /// Returns null when nothing is selected or the id doesn't
  /// match a known folder node (defensive - the canvas only
  /// emits folder ids from the indexing spine).
  const selectedIndexPath = $derived.by<string | null>(() => {
    if (selectedIndexId === null) return null;
    if (selectedIndexId === "") return "";
    if (selectedIndexId.startsWith("directory:")) {
      return selectedIndexId.slice("directory:".length);
    }
    return null;
  });
  const selectedIndexLabel = $derived.by<string>(() => {
    if (selectedIndexPath === null) return "";
    if (selectedIndexPath === "") return workspace.info?.label ?? "workspace";
    return basename(selectedIndexPath);
  });

  // ---- carousel state ----------------------------------------------------

  // DashboardTab passes the slide cursor in (tab.carouselSlide, which the
  // layout persists, so a window reload restores the slide the user was
  // last on) plus `onSlideChange` to write moves back. The carousel is
  // CONTROLLED: tab.carouselSlide is the single source of truth, so the
  // dots stay in sync with no snapshot to drift, and a host that passes no
  // `onSlideChange` stays on the slide it passed. `active` is false while
  // the tab is hidden; the carousel then force-pauses auto-rotate and the
  // indexing poll.
  type Props = {
    selectedIndexId?: string | null;
    /// The directories opened on the Search slide: workspace-relative
    /// paths, without the root, which is always open. The host keeps them
    /// (a Dashboard tab saves them with its layout).
    expandedIndexDirs?: string[];
    collapsedIndexDirs?: string[];
    inspectorWidth?: number;
    slide?: number;
    onSlideChange?: (slide: number) => void;
    active?: boolean;
    /// Slide indices the user switched off in the Dashboard tab menu.
    /// Auto-rotate and arrow nav skip these, and the dots hide
    /// them. Empty (the default) means every slot participates.
    disabledSlots?: number[];
    /// Per-tab auto-rotate opt-out. False suppresses
    /// auto-advance for this tab even when the global cycling pref is on;
    /// manual nav (arrows / dots) still works. Default true.
    autoRotate?: boolean;
  };
  let {
    selectedIndexId = $bindable(null),
    expandedIndexDirs = $bindable([]),
    collapsedIndexDirs = $bindable([]),
    inspectorWidth = $bindable(320),
    slide = DASHBOARD_METRICS_SLIDE,
    onSlideChange,
    active = true,
    disabledSlots = [],
    autoRotate = true,
  }: Props = $props();

  // The slot walks in state/tabs read the switched-off set from a
  // `disabledSlots` field, the way a tab carries it; this carousel has
  // only the prop.
  const slots = $derived({ disabledSlots });
  /// Enabled slide indices in order; backs the pagination dots so a
  /// disabled slot never gets a dot to click.
  const enabledSlots = $derived(
    DASHBOARD_SLOT_ORDER.filter((i) =>
      dashboardSlotEnabled(slots, i),
    ),
  );
  // Clamp the controlled cursor to range, then off any disabled slot to
  // the first enabled one. The template reads the current slot from
  // `slideIndex`, a derived view of the prop, not local state, so there
  // is nothing to keep in sync.
  const slideIndex = $derived.by(() => {
    const clamped = Math.min(
      Math.max(0, Math.floor(slide)),
      DASHBOARD_SLOT_COUNT - 1,
    );
    return dashboardSlotEnabled(slots, clamped)
      ? clamped
      : firstEnabledSlot(slots);
  });
  let hovering = $state(false);
  let focused = $state(false);
  /// `cycling` is the explicit, persisted preference. `hovering` /
  /// `focused` form the transient pause that lets users finish
  /// reading a slide; both axes independently suppress the timer.
  /// Defaults to true so `undefined` reads as "auto-rotate on".
  const cycling = $derived<boolean>(
    currentPreferences()?.empty_pane_carousel_cycling ?? true,
  );
  const paused = $derived(
    hovering || focused || !cycling || !active || !autoRotate,
  );

  /// Auto-rotate while neither hovered nor focused AND the user
  /// hasn't explicitly stopped the cycle. Reset the interval on
  /// every dependency change (slideIndex bumped by keyboard
  /// nudges, paused toggled by hover/focus/cycling) so manual nav
  /// doesn't lose the next-tick budget.
  $effect(() => {
    void slideIndex;
    void disabledSlots;
    if (paused) return;
    const handle = window.setInterval(() => {
      onSlideChange?.(nextEnabledSlot(slots, slideIndex));
    }, 5000);
    return () => window.clearInterval(handle);
  });

  async function toggleCycling(): Promise<void> {
    const next = !cycling;
    try {
      await api.setEmptyPaneCarouselCycling(next);
      const prefs = currentPreferences();
      if (prefs) prefs.empty_pane_carousel_cycling = next;
    } catch (err) {
      ui.status = `carousel toggle failed: ${(err as Error).message}`;
    }
  }

  function prev(): void {
    onSlideChange?.(prevEnabledSlot(slots, slideIndex));
  }
  function next(): void {
    onSlideChange?.(nextEnabledSlot(slots, slideIndex));
  }
  function goTo(i: number): void {
    if (!dashboardSlotEnabled(slots, i)) return;
    onSlideChange?.(
      ((i % DASHBOARD_SLOT_COUNT) + DASHBOARD_SLOT_COUNT) %
        DASHBOARD_SLOT_COUNT,
    );
  }
  function onKeyDown(e: KeyboardEvent): void {
    if (e.key === "ArrowLeft") {
      e.preventDefault();
      prev();
    } else if (e.key === "ArrowRight") {
      e.preventDefault();
      next();
    }
  }

  $effect(() => {
    if (slideIndex !== 1 || !active) return;
    return untrack(() => indexingCache.observe());
  });

  // Missing rows only mean deletion after the replacement has completed.
  $effect(() => {
    const tree = indexingCache.tree;
    if (!tree || !indexingCache.revision || slideIndex !== 1) return;
    const opened = expandedIndexDirs.filter((path) => tree.rows.has(path));
    const closed = collapsedIndexDirs.filter((path) => tree.rows.has(path));
    if (opened.length !== expandedIndexDirs.length) expandedIndexDirs = opened;
    if (closed.length !== collapsedIndexDirs.length) collapsedIndexDirs = closed;
    if (selectedIndexPath && !tree.rows.has(selectedIndexPath)) selectedIndexId = null;
  });

</script>

<!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
<!-- svelte-ignore a11y_no_noninteractive_tabindex -->
<div
  class="carousel"
  class:carousel-wide={slideIndex === 1 || slideIndex === DASHBOARD_METRICS_SLIDE}
  role="region"
  aria-label="Dashboard carousel"
  aria-roledescription="carousel"
  tabindex="0"
  onmouseenter={() => (hovering = true)}
  onmouseleave={() => (hovering = false)}
  onfocusin={() => (focused = true)}
  onfocusout={() => (focused = false)}
  onkeydown={onKeyDown}
>
  <!-- The indexing and Metrics slides drop the 720px stage cap: the
       graph fills the tab width/height (minus a 10px breathing
       border), and the Metrics cards lay out in a grid under the
       slide's own, wider cap. The About + Workspace slides keep the
       centered column: their content is text-shaped and centered
       reads better there. -->
  <div class="slide-stage" class:slide-stage-wide={slideIndex === 1 || slideIndex === DASHBOARD_METRICS_SLIDE}>
    {#if slideIndex === DASHBOARD_METRICS_SLIDE}
      <MetricsSlide {active} />
    {:else if slideIndex === 2}
      <!-- About slot (id 2, shown last): version + attributions plus
           a "Fund the work" CTA with the donation QR + the website
           / source links, so the user has one self-contained
           surface to learn what chan is and how to support it. -->
      <div
        class="slide slide-about"
        class:slide-overflows={aboutOverflows}
        aria-label="About"
        use:watchOverflow
      >
        <div class="slide-body">
          <div class="slide-title">About</div>
          <div class="about-grid">
            <span class="k">chan version</span>
            <span class="v mono">{buildInfo?.version ?? "n/a"}</span>
            <span class="k">build</span>
            <span class="v mono">{buildInfo?.build ?? "n/a"}</span>
          </div>

          <div class="about-links">
            <a
              class="about-link"
              href="https://chan.app"
              onclick={openAboutLink}
              target="_blank"
              rel="noopener"
              title="chan.app"
            >
              <Globe size={14} strokeWidth={1.75} aria-hidden="true" />
              <span>chan.app</span>
            </a>
            <a
              class="about-link"
              href="https://github.com/hexcroft/chan"
              onclick={openAboutLink}
              target="_blank"
              rel="noopener"
              title="github.com/hexcroft/chan"
            >
              <CodeXml size={14} strokeWidth={1.75} aria-hidden="true" />
              <span>github.com/hexcroft/chan</span>
            </a>
          </div>

          <div class="about-fund">
            <div class="fund-copy">
              <div class="fund-title">Fund the work</div>
              <p class="fund-text">
                Chan is independent software. Small tips help cover time
                spent on releases, packaging, and documentation.
                Share the love, cheers!
              </p>
            </div>
            <img
              class="fund-qr"
              src={withTokenQuery("/qr-donate.png")}
              alt="Donation QR code"
              width="160"
              height="160"
            />
          </div>

          <!-- Separator below the Fund-the-work QR, above the
               free/open-source tagline. -->
          <div class="about-sep" role="separator" aria-hidden="true"></div>

          <!-- A one-line statement that chan is built on open source and is
               itself free/open-source. The detailed dependency list is too
               much for the About page, and the license link
               lives in the repository rather than on this surface. -->
          <div class="about-credits">
            <p class="credits-tagline">
              Built on a strong open-source foundation. Chan is free and
              open-source software.
            </p>
          </div>
        </div>
      </div>
    {:else if slideIndex === 0}
      <!-- Workspace slot (id 0, shown after Metrics) hosts `WorkspaceInfoBody`,
           the same inspector body the file browser shows when the
           workspace-root row is selected. `WorkspaceInfoBody` owns its own
           scroll affordance via the slide's `overflow: auto`. -->
      <div class="slide slide-workspace" aria-label="Workspace info">
        <div class="slide-body">
          <div class="slide-title">Workspace</div>
          <div class="workspace-info-host">
            <WorkspaceInfoBody
              variant="dashboard"
              onLanguageClick={openGraphForLanguage}
              onContactNavigate={openGraphForContact}
            />
          </div>
        </div>
      </div>
    {:else}
      <div class="slide slide-indexing" aria-label="Indexing graph">
        <!-- The slot is labelled "Search": the graph itself is the indexing
             spine, so its aria-label stays "Indexing graph". -->
        <div class="slide-title">Search</div>
        <div class="indexing-status" role="status">
          {#if indexingCache.error && indexingCache.tree}
            {indexingCache.error}
          {:else if !indexingCache.revision && indexingCache.loading}
            Reading directories...
          {:else if activity}
            {activity}
          {:else if foldedCount > 0}
            {foldedCount.toLocaleString()} directories grouped
          {/if}
        </div>
        {#if indexingCache.error && !indexingCache.tree}
          <div class="indexing-stub">
            <p>Couldn't load indexing state.</p>
            <p class="indexing-state">{indexingCache.error}</p>
          </div>
        {:else if !indexingCache.tree && indexingCache.loading}
          <div class="indexing-stub">
            <p>Loading indexing state...</p>
          </div>
        {:else if !indexingCache.tree}
          <div class="indexing-stub">
            <p>Indexing state unavailable.</p>
          </div>
        {:else if indexingGraph.nodes.length === 0}
          <div class="indexing-stub">
            <p>No directories to graph yet.</p>
            {#if indexLabel}
              <p class="indexing-state">currently {indexLabel}</p>
            {/if}
          </div>
        {:else}
          <div class="indexing-row" class:details-settling={detailsSettling}>
            <div class="indexing-graph-host">
              <GraphCanvas
                open={slideIndex === 1}
                paused={!active}
                nodes={indexingGraph.nodes}
                edges={indexingGraph.edges}
                visibleNodeIds={indexingGraph.ids}
                treeLayout
                {activeDirs}
                {directoryStates}
                {viewport}
                onZoom={zoomIndex}
                visibleEdges={indexingGraph.edges}
                focalIds={indexingFocal}
                focalAnchor="bounds"
                selectedId={selectedIndexId}
                onSelect={onIndexingSelect}
                onSetAsScope={toggleIndexingDirectory}
                expansionFitRequest={indexingFit}
              />
            </div>
            <!-- Selecting a directory node surfaces the same
                 FileInfoBody (via InspectorBody's directory arm)
                 that the File Browser + Graph tab use for folder
                 rows. Clicking the canvas background calls
                 onSelect(null) which clears `selectedIndexId`; the
                 inspector collapses with it. -->
            {#if selectedIndexPath !== null}
              <Inspector
                title={selectedIndexLabel}
                floating
                reserveSpace={!detailsSettling}
                bind:width={inspectorWidth}
                onClose={() => onIndexingSelect(null)}
              >
                <div class="indexing-inspector-body">
                  {#if selectedCoverage}
                    <div class="index-coverage">
                      {#if selectedCoverage.indexable_files}
                        {selectedCoverage.indexed_files.toLocaleString()}/{selectedCoverage.indexable_files.toLocaleString()} indexed
                      {:else}
                        No indexable files
                      {/if}
                    </div>
                  {/if}
                  <!-- This index-graph inspector is directory-only and
                       read-only. Suppress Upload (allowUpload=false) and bind
                       the same dir helpers the File Browser tree menu uses, so
                       it offers Show Directory / Graph from here / New Terminal
                       (Download stays). Each guards on selectedIndexPath; the
                       block is already gated on it being non-null. -->
                  <InspectorBody
                    selection={{
                      kind: "directory",
                      path: selectedIndexPath,
                      label: selectedIndexLabel,
                    }}
                    showRefs={false}
                    allowUpload={false}
                    onReveal={() => {
                      if (selectedIndexPath === null) return;
                      revealPathInBrowser(selectedIndexPath, {
                        enter: true,
                        inspectorOpen: true,
                      });
                    }}
                    onSetAsScope={() => {
                      if (selectedIndexPath === null) return;
                      openFsGraphForDirectory(selectedIndexPath);
                    }}
                    onNewTerminal={() => {
                      if (selectedIndexPath === null) return;
                      openTerminalInPane(
                        layout.activePaneId,
                        terminalFromHereTarget(selectedIndexPath, true),
                      );
                    }}
                  />
                </div>
              </Inspector>
            {/if}
          </div>
          <div class="indexing-legend" aria-hidden="true">
            <span class="legend-pair">
              <span class="dot" style="background: var(--accent);"></span>
              indexed
            </span>
            {#if activeDirs.size}
              <span class="legend-pair">
                <span class="dot pulse" style="background: var(--g-doc);"></span>
                indexing
              </span>
            {/if}
            {#if new Set(directoryStates.values()).has("empty")}
              <span class="legend-pair">
                <span class="dot" style="background: var(--text-secondary);"></span>
                no indexable files
              </span>
            {/if}
            {#if new Set(directoryStates.values()).has("pending")}
              <span class="legend-pair">
                <span class="dot" style="background: var(--g-language); opacity: 0.65;"></span>
                pending
              </span>
            {/if}
          </div>
          {#if hasOpenableNodes}
            <div class="indexing-hint">double-click a directory to collapse or expand it</div>
          {/if}
        {/if}
      </div>
    {/if}
  </div>

  <div class="carousel-controls">
    <button
      class="nav-arrow"
      type="button"
      onclick={prev}
      aria-label="previous slide"
    >
      <ChevronLeft size={16} strokeWidth={1.75} aria-hidden="true" />
    </button>
    <div class="dots" role="tablist" aria-label="carousel slides">
      {#each enabledSlots as i (i)}
        <button
          type="button"
          class="dot-btn"
          class:active={slideIndex === i}
          role="tab"
          aria-selected={slideIndex === i}
          aria-label={DASHBOARD_SLOT_LABELS[i]}
          onclick={() => goTo(i)}
        ></button>
      {/each}
    </div>
    <button
      class="nav-arrow"
      type="button"
      onclick={next}
      aria-label="next slide"
    >
      <ChevronRight size={16} strokeWidth={1.75} aria-hidden="true" />
    </button>
    <!-- Persisted cycle toggle. Sits to the right of the dots so it
         doesn't compete with the navigation affordances; the icon
         mirrors the standard play/pause-while-cycling convention.
         Pointer-hover-pause and focus-pause stay independent (those
         are transient, this one is the explicit user choice). -->
    <button
      class="cycle-toggle"
      type="button"
      onclick={toggleCycling}
      aria-label={cycling ? "stop carousel cycle" : "resume carousel cycle"}
      title={cycling ? "Stop cycling" : "Resume cycling"}
    >
      {#if cycling}
        <Pause size={14} strokeWidth={1.75} aria-hidden="true" />
      {:else}
        <Play size={14} strokeWidth={1.75} aria-hidden="true" />
      {/if}
    </button>
  </div>
</div>

<style>
  .carousel {
    /* The carousel must size to its tab host. `flex: 1` +
       `min-height: 0` lets it fill the Dashboard tab's flex column
       without trapping overflow at the carousel root. Slide-level
       scroll handles content that overflows the current size;
       resizing the host tab reflows naturally because the
       slide-stage uses the parent's box. */
    flex: 1;
    min-height: 0;
    min-width: 0;
    display: flex;
    flex-direction: column;
    align-items: center;
    padding: 2rem 1rem 1rem;
    outline: none;
    gap: 1rem;
  }
  /* Slides use a centered-stack rhythm (soft type, secondary
     color). The stage fills the remaining vertical space inside the
     carousel; each slide scrolls independently when its content
     exceeds the stage. */
  .slide-stage {
    display: flex;
    flex-direction: column;
    align-items: stretch;
    flex: 1;
    min-height: 0;
    width: 100%;
    max-width: 720px;
  }
  /* Wide variant, for the indexing and Metrics slides. The graph
     slide needs the full tab width/height to read; the column cap
     that suits About + Workspace text content makes the spine look
     constrained to a vertical band, and the Metrics slide caps its
     own width and centers itself in the stage. `max-width: none`
     drops the 720px cap; the carousel-wide variant tightens the
     carousel's own padding so the breathing border around the canvas
     reads as ~10px instead of the 16-32px the About/Workspace slides
     want. */
  .slide-stage-wide {
    max-width: none;
  }
  .carousel-wide {
    padding: 10px 10px 1rem;
  }
  .slide {
    display: flex;
    flex-direction: column;
    align-items: center;
    gap: 1.25rem;
    color: var(--text-secondary);
    flex: 1;
    min-height: 0;
    width: 100%;
    /* Slide owns the vertical overflow so the inspector / about
       content stays scrollable when the tab shrinks. Horizontal
       stays hidden so the dot/nav row below the stage never
       wraps. */
    overflow-y: auto;
    overflow-x: hidden;
  }
  /* The Workspace and About slides keep the stage's whole box and their own
     scroll, and hold their content in a body with auto margins. The margins
     take only the room the slide has to spare: in a slide larger than the
     body they put it in the middle on both axes, and in a smaller one they
     are zero, so the body starts at the slide's top and scrolls from its
     first line. `justify-content: center` would push a taller body's first
     lines above the scroll origin, out of reach. */
  .slide-body {
    display: flex;
    flex-direction: column;
    flex: none;
    width: 100%;
    margin: auto;
  }
  .slide-title {
    font-size: 14px;
    letter-spacing: 0.05em;
    text-transform: uppercase;
    color: var(--text-secondary);
    opacity: 0.7;
  }
  /* --- Slide 2 (About) --- */
  .slide-about {
    align-items: stretch;
    color: var(--text);
    opacity: 1;
    /* The side padding sits inside the column's width, so the content is
       centered in the column rather than 4px right of its middle. */
    box-sizing: border-box;
    padding: 0 0.25rem;
  }
  /* A slide that scrolls ends with a bottom pad matching the carousel's own
     2rem above the slide; without it the credits line ends flush against the
     stage edge while the top of the same card keeps its margin. A slide that
     fits takes none, since the pad would take room from below the body and
     move it off the middle. */
  .slide-about.slide-overflows {
    padding-bottom: 2rem;
  }
  .slide-about .slide-body {
    gap: 0.9rem;
  }
  .slide-about .slide-title {
    align-self: center;
  }
  .about-grid {
    display: grid;
    grid-template-columns: max-content 1fr;
    gap: 6px 14px;
    font-size: 13px;
    width: 100%;
  }
  .about-grid .k {
    color: var(--text-secondary);
  }
  .about-grid .v {
    color: var(--text);
  }
  .about-grid .v.mono {
    font-family: ui-monospace, SFMono-Regular, Menlo, monospace;
  }
  /* Chan's own license sits on the version row, spaced from the
     version string and styled as a link rather than mono text. */
  .about-links {
    display: flex;
    flex-wrap: wrap;
    gap: 0.5rem 1rem;
    font-size: 13px;
  }
  .about-link {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    color: var(--link, var(--text));
    text-decoration: none;
  }
  .about-link:hover,
  .about-link:focus-visible {
    text-decoration: underline;
  }
  .about-fund {
    display: flex;
    gap: 1rem;
    align-items: center;
    padding-top: 0.5rem;
    border-top: 1px dashed var(--border);
    flex-wrap: wrap;
  }
  .fund-copy {
    flex: 1;
    min-width: 200px;
  }
  .fund-title {
    font-size: 14px;
    font-weight: 600;
    color: var(--text);
    margin-bottom: 4px;
  }
  .fund-text {
    margin: 0;
    color: var(--text-secondary);
    font-size: 13px;
    line-height: 1.4;
  }
  .fund-qr {
    width: 160px;
    height: 160px;
    image-rendering: pixelated;
    border-radius: 6px;
    background: #fff;
    padding: 6px;
    flex-shrink: 0;
  }
  /* Separator between the Fund-the-work QR and the free/open-source
     tagline below it. */
  .about-sep {
    height: 1px;
    background: var(--border);
    opacity: 0.6;
    margin: 0.25rem 0;
  }
  /* Open-source attribution. A flowing credits paragraph rather
     than the k/v grid above, since the library list is long; same
     muted/underlined-link treatment as the licenses block. */
  .about-credits {
    width: 100%;
    font-size: 13px;
    display: flex;
    flex-direction: column;
    gap: 6px;
  }
  .about-credits .credits-tagline {
    color: var(--text);
    margin: 0;
  }
  /* --- Slide 0 (Workspace info) --- */
  .slide-workspace {
    align-items: stretch;
    padding: 0;
    color: var(--text);
    opacity: 1;
  }
  .slide-workspace .slide-body {
    gap: 0.5rem;
  }
  .slide-workspace .slide-title {
    align-self: center;
  }
  /* --- Slide 1 (Indexing graph) --- */
  /* `slide` defaults to `align-items: center` which would collapse
     the canvas host to its intrinsic width. The indexing slide
     wants the spine to occupy the full slide width, so we stretch
     the cross-axis here. */
  .slide-indexing {
    align-items: stretch;
    gap: 0.5rem;
    color: var(--text);
    opacity: 1;
    overflow: hidden;
  }
  .slide-indexing .slide-title {
    align-self: center;
  }
  /* A waiting, error or empty note takes the graph's place: auto margins put
     it in the middle of the room under the title, across and down, as the
     Metrics slide places its body. */
  .indexing-stub {
    text-align: center;
    max-width: 360px;
    margin: auto;
    font-size: 13px;
    line-height: 1.45;
    color: var(--text-secondary);
  }
  .indexing-stub p {
    margin: 0 0 0.5rem;
  }
  /* The note's box ends at its last line, so its text is what is centered. */
  .indexing-stub p:last-child {
    margin-bottom: 0;
  }
  .indexing-state {
    color: var(--warn-text);
    font-size: 12px;
  }
  /* GraphCanvas fills its host. The host itself flex-grows inside
     the slide so the spine renders into the full available area and
     reflows with the Dashboard tab resize, just like the main Graph
     tab. `.indexing-row` wraps the canvas host + the inline
     inspector side-by-side; the host flex-grows so the inspector
     slides in without pushing the graph off-screen. */
  .indexing-row {
    flex: 1;
    min-height: 0;
    width: 100%;
    display: flex;
    flex-direction: row;
    align-items: stretch;
    min-width: 0;
    position: relative;
    isolation: isolate;
    overflow-x: auto;
  }
  /* Details as a click has just opened it: see `settleDetails`. */
  .indexing-row.details-settling :global(aside.inspector) {
    pointer-events: none;
  }
  .indexing-graph-host {
    flex: 1;
    min-height: 0;
    min-width: 200px;
    position: relative;
  }
  .indexing-inspector-body {
    flex: 1;
    min-height: 0;
    overflow: auto;
    padding: 0.5rem 0.75rem;
  }
  .indexing-status, .index-coverage {
    min-height: 1.3em;
    text-align: center;
    font-size: 12px;
    color: var(--text-secondary);
  }
  .index-coverage {
    text-align: left;
    padding-bottom: 8px;
  }
  .indexing-legend {
    display: flex;
    justify-content: center;
    flex-wrap: wrap;
    gap: 14px;
    font-size: 11px;
    color: var(--text-secondary);
    margin-top: 4px;
    align-self: center;
  }
  .indexing-hint {
    font-size: 11px;
    color: var(--text-secondary);
    margin-top: 2px;
    align-self: center;
  }
  .indexing-legend .legend-pair {
    display: inline-flex;
    align-items: center;
    gap: 4px;
  }
  .indexing-legend .dot {
    width: 8px;
    height: 8px;
    border-radius: 50%;
  }
  /* Indexing-state legend pulse mirrors the GraphCanvas pulse on
     in-flight directory nodes (alpha modulation, ~1100ms cycle).
     The canvas paint loop handles the node-level animation in JS;
     this keyframe keeps the legend swatch in sync visually. */
  .indexing-legend .dot.pulse {
    animation: indexing-pulse 1.1s ease-in-out infinite;
  }
  @keyframes indexing-pulse {
    0%, 100% { opacity: 1; }
    50%      { opacity: 0.55; }
  }
  @media (prefers-reduced-motion: reduce) {
    .indexing-legend .dot.pulse {
      animation: none;
    }
  }
  /* --- Controls --- */
  .carousel-controls {
    display: flex;
    align-items: center;
    gap: 8px;
    padding-top: 0.25rem;
  }
  .nav-arrow,
  .cycle-toggle {
    background: none;
    border: 0;
    padding: 4px;
    color: var(--text-secondary);
    cursor: pointer;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    border-radius: 4px;
    opacity: 0.5;
    transition: opacity 120ms ease, background 120ms ease;
  }
  .nav-arrow:hover,
  .cycle-toggle:hover {
    opacity: 1;
    background: var(--hover-bg);
  }
  /* Soft separator between the navigation cluster and the
     cycle toggle so they read as two control groups. */
  .cycle-toggle {
    margin-left: 6px;
    border-left: 1px solid var(--border);
    border-radius: 0 4px 4px 0;
    padding-left: 8px;
  }
  .dots {
    display: inline-flex;
    gap: 6px;
  }
  .dot-btn {
    width: 7px;
    height: 7px;
    border-radius: 50%;
    border: 0;
    padding: 0;
    background: var(--text-secondary);
    opacity: 0.35;
    cursor: pointer;
    transition: opacity 120ms ease, transform 120ms ease;
  }
  .dot-btn:hover {
    opacity: 0.7;
  }
  .dot-btn.active {
    opacity: 0.9;
    transform: scale(1.2);
  }
  /* No inset focus ring here. The surrounding `.pane.focused` style
     (Pane.svelte) already draws the focus indicator around the
     entire pane in the multi-pane case; a second 2px ring around
     just the carousel body would paint a visibly thicker border on
     the body than along the top-bar chrome. Single-pane empty
     carousels have no indicator either way (there's only one pane to
     be focused). */
</style>
