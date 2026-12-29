/** Fields of the view that are never stored: a change to one of them alone is not an edit. */
const VIEW_ONLY_FIELDS = ['apiKeyConfigured', 'keyRevision'];

const contentOf = (entry: object): string =>
  JSON.stringify(
    Object.entries(entry)
      .filter(([field, value]) => value !== undefined && !VIEW_ONLY_FIELDS.includes(field))
      .sort(([a], [b]) => (a < b ? -1 : 1)),
  );

export interface ListChanges<T> {
  changed: T[];
  removedIds: string[];
}

/**
 * The entries of a settings list as this screen last loaded or saved them.
 *
 * A save sends only the difference to them, because another app instance can change the stored
 * list after this screen loaded it.
 */
export class StoredList<T extends { id: string }> {
  private readonly entries: Map<string, T | null>;

  constructor(entries: T[]) {
    this.entries = new Map(entries.map((entry) => [entry.id, entry]));
  }

  /** Makes a later save remove the entry, also when no save of this screen stored it. */
  expectStored(id: string): void {
    if (!this.entries.has(id)) this.entries.set(id, null);
  }

  get(id: string): T | null | undefined {
    return this.entries.get(id);
  }

  /** The changes that `entries` needs, or null without any. */
  changes(entries: T[]): ListChanges<T> | null {
    const ids = new Set(entries.map(({ id }) => id));
    // A stored entry without an id cannot be addressed, so it stays as it is.
    const changed = entries.filter((entry) => {
      const stored = this.entries.get(entry.id);
      return entry.id && (!stored || contentOf(stored) !== contentOf(entry));
    });
    const removedIds = [...this.entries.keys()].filter((id) => id && !ids.has(id));
    return changed.length > 0 || removedIds.length > 0 ? { changed, removedIds } : null;
  }

  /** Records changes that a save stored. `stored` maps an entry to what the backend view returns for it. */
  settle({ changed, removedIds }: ListChanges<T>, stored: (entry: T) => T = (entry) => entry): void {
    for (const id of removedIds) this.entries.delete(id);
    for (const entry of changed) this.entries.set(entry.id, stored(entry));
  }
}
