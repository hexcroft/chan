// A page whose hubs save classically: the kind a hub has where no sync module is registered.

import { configureReplicaSync } from "../state/tabDocs.svelte";

/// Leaves the page with no sync module, so every hub a load installs from here on saves classically, with no pump. The sync module registers itself once, as it loads, and a page's module graph can load it late (a tab's close imports it), so it is loaded here first: nothing registers it again in the middle of a test.
export async function useClassicHubs(): Promise<void> {
  await import("../state/docSyncReplica.svelte");
  configureReplicaSync(null);
}
