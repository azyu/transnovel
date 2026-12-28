import type { ProviderConfig } from './types';

/**
 * Keys typed in the settings screen that no save has stored yet.
 *
 * The provider list holds only `keyRevision`, a number for one typed key, so saved state and
 * queued save snapshots never contain a key. A save looks the key up when it runs, and only for
 * the revision in its snapshot: a snapshot of an older edit sends no key. A successful save drops
 * the key; nothing records keys the backend already holds.
 */
export class PendingKeys {
  private nextRevision = 0;
  private readonly keys = new Map<string, { revision: number; apiKey: string }>();

  /** Holds a newly typed key for the provider and returns its revision. */
  stage(providerId: string, apiKey: string): number {
    this.nextRevision += 1;
    this.keys.set(providerId, { revision: this.nextRevision, apiKey });
    return this.nextRevision;
  }

  discard(providerId: string): void {
    this.keys.delete(providerId);
  }

  /** Provider ids with a waiting key. */
  waiting(): string[] {
    return [...this.keys.keys()];
  }

  /**
   * The provider list to send, without `keyRevision`. A provider gets its waiting key when the key
   * belongs to the provider's revision; `revisions` names the keys sent.
   */
  payload(providers: ProviderConfig[]): { providers: ProviderConfig[]; revisions: Map<string, number> } {
    const revisions = new Map<string, number>();
    const sent = providers.map(({ keyRevision, ...provider }) => {
      const waiting = this.keys.get(provider.id);
      if (keyRevision === undefined || waiting?.revision !== keyRevision) return provider;
      revisions.set(provider.id, keyRevision);
      return { ...provider, apiKey: waiting.apiKey };
    });
    return { providers: sent, revisions };
  }

  /** Drops the keys a successful save stored, unless a newer key was typed meanwhile. */
  settle(revisions: Map<string, number>): void {
    for (const [providerId, revision] of revisions) {
      if (this.keys.get(providerId)?.revision === revision) this.keys.delete(providerId);
    }
  }
}
