import { describe, expect, it } from 'vitest';
import { PendingKeys } from './pendingKeys';
import type { ProviderConfig } from './types';

const provider = (extra: Partial<ProviderConfig> = {}): ProviderConfig => ({
  id: 'p',
  type: 'gemini',
  name: 'G',
  baseUrl: '',
  ...extra,
});

describe('PendingKeys', () => {
  it('sends a key only with the edit that typed it and keeps nothing once it is saved', () => {
    const keys = new PendingKeys();
    const first = keys.stage('p', 'fake-first-157');
    const staleSnapshot = [provider({ keyRevision: first })];
    const second = keys.stage('p', 'fake-second-157');
    const snapshot = [provider({ keyRevision: second })];

    // A queued snapshot of an older edit sends no key; the newest edit wins.
    const stale = keys.payload(staleSnapshot);
    expect(stale.providers[0]).not.toHaveProperty('apiKey');
    expect(stale.providers[0]).not.toHaveProperty('keyRevision');
    expect(stale.revisions.size).toBe(0);

    const sent = keys.payload(snapshot);
    expect(sent.providers[0]).toMatchObject({ apiKey: 'fake-second-157' });
    expect(sent.providers[0]).not.toHaveProperty('keyRevision');
    // Until a save succeeds, the key is sent again (retry).
    expect(keys.payload(snapshot).providers[0]).toMatchObject({ apiKey: 'fake-second-157' });

    keys.settle(sent.revisions);
    expect(keys.waiting()).toEqual([]);
    expect(JSON.stringify(keys.payload(snapshot))).not.toContain('fake-');
    expect(JSON.stringify(keys.payload(staleSnapshot))).not.toContain('fake-');
  });

  it('keeps a newer key when the save of an older one succeeds', () => {
    const keys = new PendingKeys();
    const older = keys.payload([provider({ keyRevision: keys.stage('p', 'fake-older-157') })]);
    const newer = keys.stage('p', 'fake-newer-157');

    keys.settle(older.revisions);

    expect(keys.waiting()).toEqual(['p']);
    expect(keys.payload([provider({ keyRevision: newer })]).providers[0]).toMatchObject({
      apiKey: 'fake-newer-157',
    });
  });

  it('drops a discarded key and leaves providers without a waiting key as they are', () => {
    const keys = new PendingKeys();
    const revision = keys.stage('p', 'fake-dropped-157');
    keys.discard('p');
    expect(keys.waiting()).toEqual([]);

    const oauth = provider({ id: 'o', type: 'openai-oauth', apiKey: '' });
    const { providers } = keys.payload([provider({ keyRevision: revision }), oauth, provider({ id: 'q' })]);
    expect(providers).toEqual([provider(), oauth, provider({ id: 'q' })]);
  });
});
