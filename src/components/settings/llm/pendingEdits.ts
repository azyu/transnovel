import type { ModelConfig, ProviderConfig } from './types';

class ListEdits<T extends { id: string }> {
  readonly changed = new Map<string, T>();
  readonly removed = new Set<string>();

  change(entry: T): void {
    this.removed.delete(entry.id);
    this.changed.set(entry.id, entry);
  }

  remove(id: string): void {
    this.changed.delete(id);
    this.removed.add(id);
  }

  get isEmpty(): boolean {
    return this.changed.size === 0 && this.removed.size === 0;
  }

  /** Adds older edits of entries without a later edit. The order stays the order of the first edit. */
  addOlder(older: ListEdits<T>): void {
    const later = [...this.changed];
    this.changed.clear();
    for (const [id, entry] of [...older.changed, ...later]) {
      if (!this.removed.has(id)) this.changed.set(id, entry);
    }
    for (const id of older.removed) if (!this.changed.has(id)) this.removed.add(id);
  }
}

/**
 * What the user did in the LLM settings screen and no save has taken yet.
 *
 * Only the handlers of the screen record edits. Edits derived from a comparison of lists would treat
 * a change of another app instance as an edit of the user, and undo it.
 */
export class PendingEdits {
  readonly providers = new ListEdits<ProviderConfig>();
  readonly models = new ListEdits<ModelConfig>();
  /** The model that the user clicked last. */
  activeModelId?: string;
  useStreaming?: boolean;

  /**
   * The backend deletes the stored models of the provider. A model moved to it by an edit that is not
   * stored yet still has its old provider there, so it needs its own removal.
   */
  removeProvider(id: string): void {
    this.providers.remove(id);
    for (const model of [...this.models.changed.values()]) {
      if (model.providerId === id) this.models.remove(model.id);
    }
  }

  get isEmpty(): boolean {
    return this.providers.isEmpty && this.models.isEmpty
      && this.activeModelId === undefined && this.useStreaming === undefined;
  }

  /** Takes back the edits of a failed save. Edits made since then win. */
  addOlder(older: PendingEdits): void {
    this.providers.addOlder(older.providers);
    this.models.addOlder(older.models);
    for (const id of this.providers.removed) this.removeProvider(id);
    this.activeModelId ??= older.activeModelId;
    this.useStreaming ??= older.useStreaming;
  }
}
