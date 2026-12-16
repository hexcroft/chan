/// Recovery copies of the text an open file tab may hold alone: here, the
/// count of the person's own edits per tab lifetime and per page, which a
/// close compares to tell typing during its question from sync progress.

// ---------------------------------------------------------------------------
// Local edits (counted per lifetime and per page; only equality is read).

const editRevisions = new Map<string, number>();
let pageEditRevision = 0;

/// A person's edit in the tab of `lifetime`: typing, a table cell, a strip,
/// a stroke. Sync, peer, MCP and reload paths never call this.
export function bumpLocalEdit(lifetime: string): void {
  editRevisions.set(lifetime, (editRevisions.get(lifetime) ?? 0) + 1);
  pageEditRevision += 1;
}

export function localEditRevision(lifetime: string): number {
  return editRevisions.get(lifetime) ?? 0;
}

export function documentEditRevision(): number {
  return pageEditRevision;
}
