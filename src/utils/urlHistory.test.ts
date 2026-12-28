import { afterEach, describe, expect, it } from 'vitest';
import { getUrlHistory, saveUrlHistory } from './urlHistory';
import { resumeAfterResetAll, suspendForResetAll } from './resetAllGate';

describe('saveUrlHistory during Reset All', () => {
  afterEach(() => {
    resumeAfterResetAll();
    localStorage.clear();
  });

  it('does not add history once a reset runs, so the cleared history stays empty', async () => {
    await suspendForResetAll();

    saveUrlHistory('history-key', 'https://example.com/1');
    expect(getUrlHistory('history-key')).toEqual([]);

    resumeAfterResetAll();
    saveUrlHistory('history-key', 'https://example.com/1');
    expect(getUrlHistory('history-key')).toEqual([{ url: 'https://example.com/1' }]);
  });
});
