// Environment shim for the site's vitest jsdom runs: the page's own storage,
// from the shared installPageStorage (see web-shared's src/__tests__/pageStorage.ts).

import { installPageStorage } from "../web-shared/src/__tests__/pageStorage";

installPageStorage();
