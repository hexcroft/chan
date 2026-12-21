// Push bounds that never bind for the small texts most replica tests use:
// the server's text budget, with no request size limit. A test of what the
// bounds themselves do passes its own.

import type { PushBounds } from "../state/replica/replica";

export const OPEN_BOUNDS: PushBounds = {
  maxEditableBytes: 2097152,
  target: Infinity,
  ceiling: Infinity,
  wrap: (push) => JSON.stringify(push),
};
