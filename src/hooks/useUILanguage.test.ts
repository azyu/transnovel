import { describe, expect, it, vi } from 'vitest';
import { loadUILanguageFlow, saveUILanguageFlow } from './useUILanguage';
import { resumeAfterResetAll, suspendForResetAll } from '../utils/resetAllGate';

describe('loadUILanguageFlow', () => {
  it('loads a persisted English UI language from settings', async () => {
    const invokeMock = vi.fn(async () => [
      { key: 'ui_language', value: 'en' },
    ]);
    const setLanguage = vi.fn();

    await loadUILanguageFlow(invokeMock as never, setLanguage);

    expect(invokeMock).toHaveBeenCalledWith('get_settings');
    expect(setLanguage).toHaveBeenCalledWith('en');
  });

  it('ignores unsupported language values and keeps the current language', async () => {
    const invokeMock = vi.fn(async () => [
      { key: 'ui_language', value: 'jp' },
    ]);
    const setLanguage = vi.fn();

    await loadUILanguageFlow(invokeMock as never, setLanguage);

    expect(setLanguage).not.toHaveBeenCalled();
  });

  it('ignores a stale persisted language after the user already changed the UI language', async () => {
    const invokeMock = vi.fn(async () => [
      { key: 'ui_language', value: 'ko' },
    ]);
    const setLanguage = vi.fn();

    await loadUILanguageFlow(
      invokeMock as never,
      setLanguage,
      () => false,
    );

    expect(setLanguage).not.toHaveBeenCalled();
  });
});

describe('saveUILanguageFlow', () => {
  it('loads the current reset revision for a new language choice in a still-open window', async () => {
    const invokeMock = vi.fn()
      .mockResolvedValueOnce([{ key: 'reset_revision', value: '123' }])
      .mockResolvedValueOnce([{ key: 'reset_revision', value: '456' }]);
    await loadUILanguageFlow(invokeMock as never, vi.fn());
    await saveUILanguageFlow(invokeMock as never, 'en');
    expect(invokeMock).toHaveBeenCalledWith('set_setting', {
      key: 'ui_language', value: 'en', resetRevision: '456',
    });
  });

  it('persists the selected UI language into settings', async () => {
    const invokeMock = vi.fn(async () => []);

    await saveUILanguageFlow(invokeMock as never, 'en');

    expect(invokeMock).toHaveBeenCalledWith('set_setting', {
      key: 'ui_language',
      value: 'en',
    });
  });
});

describe('saveUILanguageFlow during Reset All', () => {
  it('holds the language save while a reset runs and writes it after the reset failed', async () => {
    const invokeMock = vi.fn(async () => []);
    await suspendForResetAll();

    await saveUILanguageFlow(invokeMock as never, 'en');
    expect(invokeMock).not.toHaveBeenCalled();

    resumeAfterResetAll();
    await vi.waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith('set_setting', { key: 'ui_language', value: 'en' }),
    );
  });
});

describe('saveUILanguageFlow after quick changes', () => {
  /** A backend whose first settings read stays open until `finishFirstRead` or `failFirstRead`. */
  const createBackend = () => {
    const stored = new Map([['reset_revision', '1']]);
    const snapshot = () => [...stored].map(([key, value]) => ({ key, value }));
    const revisions: (string | undefined)[] = [];
    let finishFirstRead!: () => void;
    let failFirstRead!: (error: Error) => void;
    const firstRead = new Promise<void>((resolve, reject) => {
      finishFirstRead = resolve;
      failFirstRead = reject;
    });
    let reads = 0;
    const invokeMock = vi.fn(
      async (cmd: string, args?: { key: string; value: string; resetRevision?: string }) => {
        if (cmd === 'get_settings') {
          reads += 1;
          if (reads === 1) await firstRead;
          return snapshot();
        }
        revisions.push(args!.resetRevision);
        stored.set(args!.key, args!.value);
      },
    );
    return { invokeFn: invokeMock as never, stored, revisions, finishFirstRead, failFirstRead };
  };
  const flush = () => new Promise((resolve) => setTimeout(resolve, 0));

  it('stores the last choice when the first settings read finishes last', async () => {
    const { invokeFn, finishFirstRead } = createBackend();
    const first = saveUILanguageFlow(invokeFn, 'en');
    const last = saveUILanguageFlow(invokeFn, 'ko');
    await flush();
    finishFirstRead();
    await Promise.all([first, last]);

    const setLanguage = vi.fn();
    await loadUILanguageFlow(invokeFn, setLanguage);
    expect(setLanguage).toHaveBeenCalledWith('ko');
  });

  it('reports a failed save and still stores the next choice', async () => {
    const { invokeFn, stored, failFirstRead } = createBackend();
    const first = saveUILanguageFlow(invokeFn, 'en');
    const last = saveUILanguageFlow(invokeFn, 'ko');
    failFirstRead(new Error('read failed'));

    await expect(first).rejects.toThrow('read failed');
    await last;
    expect(stored.get('ui_language')).toBe('ko');
  });

  it('reads the reset revision when a waiting save starts', async () => {
    const { invokeFn, stored, revisions, finishFirstRead } = createBackend();
    const first = saveUILanguageFlow(invokeFn, 'en');
    const last = saveUILanguageFlow(invokeFn, 'ko');
    await flush();
    stored.set('reset_revision', '2');
    finishFirstRead();
    await Promise.all([first, last]);

    expect(revisions).toEqual(['2', '2']);
  });

  it('makes Reset All wait for the running and the waiting save', async () => {
    const { invokeFn, stored, finishFirstRead } = createBackend();
    void saveUILanguageFlow(invokeFn, 'en');
    void saveUILanguageFlow(invokeFn, 'ko');
    const suspended = suspendForResetAll();
    try {
      finishFirstRead();
      await suspended;
      expect(stored.get('ui_language')).toBe('ko');
    } finally {
      resumeAfterResetAll();
    }
  });

  it('stores a choice made after a failed reset over the save that the reset held', async () => {
    const { invokeFn, stored, finishFirstRead } = createBackend();
    await suspendForResetAll();
    await saveUILanguageFlow(invokeFn, 'en');
    resumeAfterResetAll();
    const last = saveUILanguageFlow(invokeFn, 'ko');
    await flush();
    finishFirstRead();
    await last;
    await flush();

    expect(stored.get('ui_language')).toBe('ko');
  });
});
