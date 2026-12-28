import { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { invoke } from '@tauri-apps/api/core';
import { ask, message } from '@tauri-apps/plugin-dialog';
import { AdvancedSettings } from './AdvancedSettings';
import { getMessages, messages } from '../../i18n';
import { useUIStore } from '../../stores/uiStore';
import { useDebugStore } from '../../stores/debugStore';
import { useCacheDeletionStore } from '../../stores/cacheDeletionStore';
import { reloadApp } from '../../utils/reloadApp';
import { endResetAll, resumeAfterResetAll } from '../../utils/resetAllGate';

vi.mock('@tauri-apps/api/core', () => ({
  invoke: vi.fn(),
}));

vi.mock('@tauri-apps/plugin-dialog', () => ({
  ask: vi.fn(),
  message: vi.fn(async () => {}),
}));

vi.mock('../../utils/reloadApp', () => ({
  reloadApp: vi.fn(),
}));

describe('AdvancedSettings', () => {
  const invokeMock = vi.mocked(invoke);
  let container: HTMLDivElement;
  let root: Root;
  let originalSettingsMessages: unknown;
  let consoleErrorSpy: ReturnType<typeof vi.spyOn>;

  beforeEach(() => {
    consoleErrorSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
    container = document.createElement('div');
    document.body.appendChild(container);
    root = createRoot(container);
    useUIStore.setState({ theme: 'dark' });
    useDebugStore.setState({ debugMode: false });
    useCacheDeletionStore.setState({ isClearingAll: false, clearingNovelKey: null });
    originalSettingsMessages = messages.settings;
    invokeMock.mockImplementation(async (command: string) => {
      if (command === 'get_cache_stats_detailed') {
        return {
          total_count: 12,
          total_hits: 34,
          by_novel: [],
        };
      }
      return undefined;
    });
  });

  afterEach(() => {
    act(() => {
      root.unmount();
    });
    container.remove();
    consoleErrorSpy.mockRestore();
    (messages as { settings: unknown }).settings = originalSettingsMessages;
    vi.clearAllMocks();
  });

  it('renders labels from settings i18n messages', async () => {
    const originalSettings = originalSettingsMessages as typeof messages.settings;
    (messages as { settings: unknown }).settings = {
      ...originalSettings,
      advanced: {
        ...originalSettings.advanced,
        title: 'Advanced title sentinel',
        description: 'Advanced description sentinel',
        cache: {
          ...originalSettings.advanced.cache,
          title: 'Cache title sentinel',
          clearAction: 'Clear cache sentinel',
        },
        debugMode: {
          ...originalSettings.advanced.debugMode,
          title: 'Debug mode sentinel',
        },
        dangerZone: {
          ...originalSettings.advanced.dangerZone,
          title: 'Danger zone sentinel',
          resetAction: 'Reset sentinel',
        },
      },
    };

    await act(async () => {
      root.render(<AdvancedSettings />);
    });

    await act(async () => {
      await Promise.resolve();
    });

    expect(container.textContent).toContain('Advanced title sentinel');
    expect(container.textContent).toContain('Advanced description sentinel');
    expect(container.textContent).toContain('Cache title sentinel');
    expect(container.textContent).toContain('Clear cache sentinel');
    expect(container.textContent).toContain('Debug mode sentinel');
    expect(container.textContent).toContain('Danger zone sentinel');
    expect(container.textContent).toContain('Reset sentinel');
  });

  describe('per-novel cache deletion', () => {
    const askMock = vi.mocked(ask);
    const messageMock = vi.mocked(message);
    const novels = [
      { novel_id: 'n1111', title: 'Target Work', site: 'syosetu', count: 7, total_hits: 2 },
      { novel_id: 'n2222', title: 'Other Work', site: 'nocturne', count: 4, total_hits: 0 },
    ];

    const deferred = <T,>() => {
      let resolve!: (value: T) => void;
      let reject!: (reason: unknown) => void;
      const promise = new Promise<T>((res, rej) => {
        resolve = res;
        reject = rej;
      });
      return { promise, resolve, reject };
    };

    let clearImpl: () => Promise<number>;
    let clearAllImpl: () => Promise<number>;
    let statsAfterClear: typeof novels | null;

    beforeEach(() => {
      clearImpl = async () => 3;
      clearAllImpl = async () => 11;
      statsAfterClear = null;
      invokeMock.mockImplementation(async (command: string) => {
        if (command === 'get_cache_stats_detailed') {
          const byNovel = statsAfterClear ?? novels;
          return {
            total_count: byNovel.reduce((sum, n) => sum + n.count, 0),
            total_hits: 2,
            by_novel: byNovel,
          };
        }
        if (command === 'clear_cache_by_novel') {
          return clearImpl();
        }
        if (command === 'clear_cache') {
          return clearAllImpl();
        }
        return undefined;
      });
    });

    const flush = async () => {
      await act(async () => {
        await Promise.resolve();
        await Promise.resolve();
      });
    };

    const renderWithNovels = async () => {
      await act(async () => {
        root.render(<AdvancedSettings />);
      });
      await flush();
    };

    const deleteButtons = () => {
      const deleteLabel = messages.settings.advanced.cache.deleteAction;
      return Array.from(container.querySelectorAll('button')).filter(
        (button) => button.textContent?.trim().endsWith(deleteLabel),
      );
    };

    const clearCalls = () =>
      invokeMock.mock.calls.filter(([command]) => command === 'clear_cache_by_novel');

    const mutatingCalls = () =>
      invokeMock.mock.calls.filter(([command]) =>
        command !== 'get_cache_stats_detailed' && command !== 'web_server_status');

    const advanced = () => messages.settings.advanced;
    const targetLabel = 'Target Work | ncode.syosetu.com | n1111';
    const otherLabel = 'Other Work | novel18.syosetu.com | n2222';

    const click = async (button: HTMLButtonElement) => {
      await act(async () => {
        button.click();
      });
    };

    it('does not delete when the confirmation is cancelled', async () => {
      askMock.mockResolvedValue(false);
      await renderWithNovels();

      await click(deleteButtons()[0]);
      await flush();

      expect(askMock).toHaveBeenCalledTimes(1);
      expect(askMock.mock.calls[0][0]).toBe(advanced().confirmClearNovelCache(targetLabel, 7));
      expect(mutatingCalls()).toHaveLength(0);
      expect(deleteButtons().every((button) => !button.disabled)).toBe(true);
    });

    it('deletes the selected work once and reports the deleted count', async () => {
      askMock.mockResolvedValue(true);
      await renderWithNovels();
      statsAfterClear = [novels[0]];

      await click(deleteButtons()[1]);
      await flush();

      expect(askMock.mock.calls[0][0]).toBe(advanced().confirmClearNovelCache(otherLabel, 4));
      expect(mutatingCalls()).toEqual([
        ['clear_cache_by_novel', { site: 'nocturne', novelId: 'n2222' }],
      ]);
      expect(messageMock).toHaveBeenCalledTimes(1);
      expect(messageMock.mock.calls[0][0]).toBe(advanced().clearNovelCacheSuccess(otherLabel, 3));
      expect(messageMock.mock.calls[0][1]).not.toMatchObject({ kind: 'error' });
      expect(container.textContent).not.toContain('Other Work');
    });

    it('names the target and its cache count when deletion fails', async () => {
      askMock.mockResolvedValue(true);
      clearImpl = async () => {
        throw 'db locked';
      };
      await renderWithNovels();
      statsAfterClear = [novels[1]];

      await click(deleteButtons()[0]);
      await flush();

      expect(container.textContent).not.toContain('Target Work');
      expect(mutatingCalls()).toEqual([
        ['clear_cache_by_novel', { site: 'syosetu', novelId: 'n1111' }],
      ]);
      expect(messageMock).toHaveBeenCalledTimes(1);
      expect(messageMock.mock.calls[0][0]).toBe(
        advanced().clearNovelCacheFailed(targetLabel, 7, 'db locked'),
      );
      expect(messageMock.mock.calls[0][1]).toMatchObject({ kind: 'error' });
      expect(deleteButtons().every((button) => !button.disabled)).toBe(true);
    });

    it('blocks other deletions while confirming and while the request is pending', async () => {
      const confirmation = deferred<boolean>();
      const request = deferred<number>();
      askMock.mockReturnValue(confirmation.promise);
      clearImpl = () => request.promise;
      await renderWithNovels();

      await click(deleteButtons()[0]);
      expect(deleteButtons()[1].disabled).toBe(true);
      await click(deleteButtons()[1]);
      expect(askMock).toHaveBeenCalledTimes(1);

      await act(async () => {
        confirmation.resolve(true);
      });
      await flush();
      expect(clearCalls()).toHaveLength(1);
      expect(deleteButtons()[0].disabled).toBe(true);
      expect(deleteButtons()[1].disabled).toBe(true);
      await click(deleteButtons()[1]);
      expect(askMock).toHaveBeenCalledTimes(1);
      expect(clearCalls()).toHaveLength(1);

      await act(async () => {
        request.resolve(3);
      });
      await flush();
      expect(deleteButtons().every((button) => !button.disabled)).toBe(true);
    });

    const clearAllButton = () => {
      const clearLabel = messages.settings.advanced.cache.clearAction;
      const button = Array.from(container.querySelectorAll('button')).find(
        (candidate) => candidate.textContent?.trim().endsWith(clearLabel),
      );
      if (!button) throw new Error('clear-all button not rendered');
      return button;
    };

    const clearAllCalls = () =>
      invokeMock.mock.calls.filter(([command]) => command === 'clear_cache');

    const deletionLock = () => {
      const { isClearingAll, clearingNovelKey } = useCacheDeletionStore.getState();
      return { isClearingAll, clearingNovelKey };
    };

    describe('between full clear and per-novel deletion', () => {
      it('blocks per-novel deletion while a full clear is confirming or pending', async () => {
        const confirmation = deferred<boolean>();
        const request = deferred<number>();
        askMock.mockReturnValueOnce(confirmation.promise);
        clearAllImpl = () => request.promise;
        await renderWithNovels();

        await click(clearAllButton());
        expect(deleteButtons().every((button) => button.disabled)).toBe(true);
        expect(deleteButtons().every((button) => button.getAttribute('aria-busy') === 'false')).toBe(true);
        await click(deleteButtons()[0]);
        expect(askMock).toHaveBeenCalledTimes(1);

        await act(async () => {
          confirmation.resolve(true);
        });
        await flush();
        expect(clearAllCalls()).toHaveLength(1);
        expect(deleteButtons().every((button) => button.disabled)).toBe(true);
        await click(deleteButtons()[1]);
        expect(askMock).toHaveBeenCalledTimes(1);
        expect(clearCalls()).toHaveLength(0);

        await act(async () => {
          request.resolve(11);
        });
        await flush();
        expect(deletionLock()).toEqual({ isClearingAll: false, clearingNovelKey: null });
        expect(deleteButtons().every((button) => !button.disabled)).toBe(true);
      });

      it('blocks full clear while a per-novel deletion is confirming or pending', async () => {
        const confirmation = deferred<boolean>();
        const request = deferred<number>();
        askMock.mockReturnValueOnce(confirmation.promise);
        clearImpl = () => request.promise;
        await renderWithNovels();

        await click(deleteButtons()[0]);
        expect(clearAllButton().disabled).toBe(true);
        expect(clearAllButton().getAttribute('aria-busy')).toBe('false');
        await click(clearAllButton());
        expect(askMock).toHaveBeenCalledTimes(1);

        await act(async () => {
          confirmation.resolve(true);
        });
        await flush();
        expect(clearCalls()).toHaveLength(1);
        expect(clearAllButton().disabled).toBe(true);
        await click(clearAllButton());
        expect(askMock).toHaveBeenCalledTimes(1);
        expect(clearAllCalls()).toHaveLength(0);

        await act(async () => {
          request.resolve(3);
        });
        await flush();
        expect(deletionLock()).toEqual({ isClearingAll: false, clearingNovelKey: null });
        expect(clearAllButton().disabled).toBe(false);
      });

      it('releases the cross lock after a failed full clear', async () => {
        const request = deferred<number>();
        askMock.mockResolvedValueOnce(true);
        clearAllImpl = () => request.promise;
        await renderWithNovels();

        await click(clearAllButton());
        await flush();
        expect(deleteButtons().every((button) => button.disabled)).toBe(true);

        await act(async () => {
          request.reject('db locked');
        });
        await flush();
        expect(deletionLock()).toEqual({ isClearingAll: false, clearingNovelKey: null });
        expect(deleteButtons().every((button) => !button.disabled)).toBe(true);
      });

      it('releases the cross lock after a failed per-novel deletion', async () => {
        const request = deferred<number>();
        askMock.mockResolvedValueOnce(true);
        clearImpl = () => request.promise;
        await renderWithNovels();

        await click(deleteButtons()[0]);
        await flush();
        expect(clearAllButton().disabled).toBe(true);

        await act(async () => {
          request.reject('db locked');
        });
        await flush();
        expect(deletionLock()).toEqual({ isClearingAll: false, clearingNovelKey: null });
        expect(clearAllButton().disabled).toBe(false);
      });

      // The opposite button is still enabled in the DOM when the first
      // handler reaches its confirmation, so only the handler guard stops it.
      it('ignores a per-novel click that lands before the full-clear lock renders', async () => {
        await renderWithNovels();
        const rowButton = deleteButtons()[0];
        askMock.mockImplementationOnce(async () => {
          rowButton.click();
          return false;
        });

        await click(clearAllButton());
        await flush();
        expect(askMock).toHaveBeenCalledTimes(1);
        expect(mutatingCalls()).toHaveLength(0);
        expect(deletionLock()).toEqual({ isClearingAll: false, clearingNovelKey: null });
      });

      it('ignores a full-clear click that lands before the per-novel lock renders', async () => {
        await renderWithNovels();
        const fullClear = clearAllButton();
        askMock.mockImplementationOnce(async () => {
          fullClear.click();
          return false;
        });

        await click(deleteButtons()[0]);
        await flush();
        expect(askMock).toHaveBeenCalledTimes(1);
        expect(mutatingCalls()).toHaveLength(0);
        expect(deletionLock()).toEqual({ isClearingAll: false, clearingNovelKey: null });
      });
    });

    describe('across a remount of the settings screen', () => {
      // Unmount and mount a fresh tree, then wait until the stats load, so the
      // assertions run against rendered rows and a loaded clear-all button.
      const remount = async () => {
        act(() => {
          root.unmount();
        });
        root = createRoot(container);
        await renderWithNovels();
        expect(deleteButtons()).toHaveLength(2);
      };

      it('keeps per-novel deletion locked until the pending request resolves', async () => {
        const request = deferred<number>();
        askMock.mockResolvedValueOnce(true);
        clearImpl = () => request.promise;
        await renderWithNovels();

        await click(deleteButtons()[0]);
        await flush();
        expect(clearCalls()).toHaveLength(1);

        await remount();
        expect(deleteButtons().every((button) => button.disabled)).toBe(true);
        expect(deleteButtons()[0].getAttribute('aria-busy')).toBe('true');
        expect(deleteButtons()[1].getAttribute('aria-busy')).toBe('false');
        await click(deleteButtons()[1]);
        expect(askMock).toHaveBeenCalledTimes(1);
        expect(clearCalls()).toHaveLength(1);

        await act(async () => {
          request.resolve(3);
        });
        await flush();
        expect(deleteButtons().every((button) => !button.disabled)).toBe(true);
      });

      it('releases the per-novel lock after a failed request', async () => {
        const request = deferred<number>();
        askMock.mockResolvedValueOnce(true);
        clearImpl = () => request.promise;
        await renderWithNovels();

        await click(deleteButtons()[0]);
        await flush();
        await remount();
        expect(deleteButtons().every((button) => button.disabled)).toBe(true);

        await act(async () => {
          request.reject('db locked');
        });
        await flush();
        expect(deleteButtons().every((button) => !button.disabled)).toBe(true);
      });

      it('keeps per-novel deletion locked while the confirmation is still open', async () => {
        const confirmation = deferred<boolean>();
        askMock.mockReturnValueOnce(confirmation.promise);
        await renderWithNovels();

        await click(deleteButtons()[0]);
        await remount();
        expect(deleteButtons().every((button) => button.disabled)).toBe(true);
        await click(deleteButtons()[1]);
        expect(askMock).toHaveBeenCalledTimes(1);

        await act(async () => {
          confirmation.resolve(false);
        });
        await flush();
        expect(clearCalls()).toHaveLength(0);
        expect(deleteButtons().every((button) => !button.disabled)).toBe(true);
      });

      it('keeps full clear locked until the pending request resolves', async () => {
        const request = deferred<number>();
        askMock.mockResolvedValueOnce(true);
        clearAllImpl = () => request.promise;
        await renderWithNovels();

        await click(clearAllButton());
        await flush();
        expect(clearAllCalls()).toHaveLength(1);

        await remount();
        expect(clearAllButton().disabled).toBe(true);
        expect(clearAllButton().getAttribute('aria-busy')).toBe('true');
        await click(clearAllButton());
        expect(askMock).toHaveBeenCalledTimes(1);

        await act(async () => {
          request.resolve(11);
        });
        await flush();
        expect(clearAllButton().disabled).toBe(false);
        expect(clearAllButton().getAttribute('aria-busy')).toBe('false');
      });

      it('releases the full-clear lock after a failed request', async () => {
        const request = deferred<number>();
        askMock.mockResolvedValueOnce(true);
        clearAllImpl = () => request.promise;
        await renderWithNovels();

        await click(clearAllButton());
        await flush();
        await remount();
        expect(clearAllButton().disabled).toBe(true);

        await act(async () => {
          request.reject('db locked');
        });
        await flush();
        expect(clearAllButton().disabled).toBe(false);
      });

      it('keeps full clear locked while the confirmation is still open', async () => {
        const confirmation = deferred<boolean>();
        askMock.mockReturnValueOnce(confirmation.promise);
        await renderWithNovels();

        await click(clearAllButton());
        await remount();
        expect(clearAllButton().disabled).toBe(true);
        await click(clearAllButton());
        expect(askMock).toHaveBeenCalledTimes(1);

        await act(async () => {
          confirmation.resolve(false);
        });
        await flush();
        expect(clearAllCalls()).toHaveLength(0);
        expect(clearAllButton().disabled).toBe(false);
      });
    });
  });

  it.each(['ko', 'en'] as const)('puts the target and counts into %s per-novel cache texts', (language) => {
    const advanced = getMessages(language).settings.advanced;
    const target = 'Sample Work | kakuyomu.jp | 1177354055';

    const confirmText = advanced.confirmClearNovelCache(target, 17);
    expect(confirmText).toContain(target);
    expect(confirmText).toContain('17');

    const successText = advanced.clearNovelCacheSuccess(target, 23);
    expect(successText).toContain(target);
    expect(successText).toContain('23');

    const failureText = advanced.clearNovelCacheFailed(target, 29, 'db locked');
    expect(failureText).toContain(target);
    expect(failureText).toContain('29');
    expect(failureText).toContain('db locked');
  });

  it.each([
    [0, 'entries'],
    [1, 'entry'],
    [2, 'entries'],
  ] as const)('renders English cache count %i with "%s"', (count, noun) => {
    const advanced = getMessages('en').settings.advanced;
    const target = 'Sample Work';

    expect(advanced.clearCacheSuccess(count)).toBe(`Deleted ${count} cache ${noun}.`);
    expect(advanced.confirmClearNovelCache(target, count)).toBe(
      `Delete ${count} translation cache ${noun} for this work?\n\n${target}\n\nThis also deletes the work's chapter translation completion records.\nThis action cannot be undone.`,
    );
    expect(advanced.clearNovelCacheSuccess(target, count)).toBe(
      `${target}\n\nDeleted ${count} translation cache ${noun}.`,
    );
    expect(advanced.clearNovelCacheFailed(target, count, 'db locked')).toBe(
      `${target} (${count} translation cache ${noun} before the request)\n\nFailed to delete cache: db locked`,
    );
  });

  describe('reset all', () => {
    const askMock = vi.mocked(ask);
    const messageMock = vi.mocked(message);
    const historyKey = 'url_history_chapter';
    let resetImpl: () => Promise<unknown>;

    beforeEach(() => {
      resetImpl = async () => 'completed';
      invokeMock.mockImplementation(async (command: string) => {
        if (command === 'get_cache_stats_detailed') {
          return { total_count: 1, total_hits: 0, by_novel: [] };
        }
        if (command === 'reset_all') {
          return resetImpl();
        }
        return undefined;
      });
      localStorage.setItem(historyKey, JSON.stringify([{ url: 'https://example.com/' }]));
      localStorage.setItem('url_history', '[]');
      localStorage.setItem('other-data', 'keep');
    });

    afterEach(() => {
      localStorage.clear();
      endResetAll();
      resumeAfterResetAll();
    });

    const advanced = () => messages.settings.advanced;

    const flush = async () => {
      await act(async () => {
        await Promise.resolve();
        await Promise.resolve();
      });
    };

    const clickReset = async () => {
      await act(async () => {
        root.render(<AdvancedSettings />);
      });
      await flush();
      const resetLabel = advanced().dangerZone.resetAction;
      const button = Array.from(container.querySelectorAll('button')).find(
        (candidate) => candidate.textContent?.trim().endsWith(resetLabel),
      );
      expect(button).toBeDefined();
      await act(async () => {
        button!.click();
      });
      await flush();
    };

    const resetCalls = () => invokeMock.mock.calls.filter(([command]) => command === 'reset_all');

    const reloadCalls = () => vi.mocked(reloadApp).mock.calls;

    it.each([
      ['first', [false]],
      ['final', [true, false]],
    ] as const)('does not reset when the %s confirmation is cancelled', async (_step, answers) => {
      for (const answer of answers) {
        askMock.mockResolvedValueOnce(answer);
      }

      await clickReset();

      expect(askMock).toHaveBeenCalledTimes(answers.length);
      expect(resetCalls()).toHaveLength(0);
      expect(localStorage.getItem(historyKey)).not.toBeNull();
      expect(messageMock).not.toHaveBeenCalled();
      expect(reloadCalls()).toHaveLength(0);
    });

    it('resets once, clears local history and reloads the app', async () => {
      askMock.mockResolvedValue(true);

      await clickReset();

      expect(askMock.mock.calls[0][0]).toBe(advanced().confirmResetAll);
      expect(askMock.mock.calls[1][0]).toBe(advanced().confirmResetAllFinal);
      expect(resetCalls()).toHaveLength(1);
      expect(localStorage.getItem(historyKey)).toBeNull();
      expect(localStorage.getItem('url_history')).toBeNull();
      expect(localStorage.getItem('other-data')).toBe('keep');
      expect(messageMock).toHaveBeenCalledWith(advanced().resetAllSuccess, {
        title: advanced().resetAllSuccessTitle,
      });
      expect(reloadCalls()).toHaveLength(1);
    });

    it('reports a failed reset and keeps local history without reloading', async () => {
      askMock.mockResolvedValue(true);
      resetImpl = async () => {
        throw 'credential store locked';
      };

      await clickReset();

      expect(resetCalls()).toHaveLength(1);
      expect(localStorage.getItem(historyKey)).not.toBeNull();
      expect(messageMock).toHaveBeenCalledWith(
        advanced().resetAllFailed('credential store locked'),
        { title: advanced().resetAllFailedTitle, kind: 'error' },
      );
      expect(reloadCalls()).toHaveLength(0);
    });

    const renderAdvanced = async () => {
      await act(async () => {
        root.render(<AdvancedSettings />);
      });
      await flush();
    };

    const resetButton = () => {
      const resetLabel = advanced().dangerZone.resetAction;
      const button = Array.from(container.querySelectorAll('button')).find(
        (candidate) => candidate.textContent?.trim().endsWith(resetLabel),
      );
      expect(button).toBeDefined();
      return button!;
    };

    it.each([
      { isClearingAll: true },
      { clearingNovelKey: 'syosetu:n1111' },
    ])('does not start a reset during a cache deletion (%o)', async (lock) => {
      useCacheDeletionStore.setState(lock);
      await renderAdvanced();
      expect(resetButton().disabled).toBe(true);
      await act(async () => resetButton().click());
      expect(askMock).not.toHaveBeenCalled();
    });

    it('opens one confirmation for a double click and across a remount', async () => {
      let answer!: (value: boolean) => void;
      askMock.mockImplementationOnce(
        () =>
          new Promise<boolean>((resolve) => {
            answer = resolve;
          }),
      );
      await renderAdvanced();

      await act(async () => {
        resetButton().click();
        resetButton().click();
      });
      expect(askMock).toHaveBeenCalledTimes(1);

      act(() => {
        root.unmount();
      });
      root = createRoot(container);
      await renderAdvanced();
      expect(resetButton().disabled).toBe(true);
      const clearButton = Array.from(container.querySelectorAll('button')).find(
        (button) => button.textContent?.trim().endsWith(advanced().cache.clearAction),
      );
      expect(clearButton?.disabled).toBe(true);
      await act(async () => {
        resetButton().click();
      });
      expect(askMock).toHaveBeenCalledTimes(1);

      answer(false);
      await flush();
      expect(clearButton?.disabled).toBe(false);
      askMock.mockResolvedValue(false);
      await act(async () => {
        resetButton().click();
      });
      await flush();
      expect(askMock).toHaveBeenCalledTimes(2);
      expect(resetCalls()).toHaveLength(0);
    });

    it('reports success when local history cannot be cleared after the reset', async () => {
      askMock.mockResolvedValue(true);
      const remove = Storage.prototype.removeItem;
      const clearSpy = vi.spyOn(Storage.prototype, 'removeItem').mockImplementation(function (this: Storage, key) {
        if (key === historyKey) throw new Error('storage denied');
        remove.call(this, key);
      });

      await clickReset();
      clearSpy.mockRestore();
      expect(localStorage.getItem(historyKey)).not.toBeNull();
      expect(localStorage.getItem('url_history')).toBeNull();

      expect(resetCalls()).toHaveLength(1);
      expect(messageMock).toHaveBeenCalledTimes(1);
      expect(messageMock.mock.calls[0][0]).toBe(advanced().resetAllSuccessHistoryKept);
      expect(reloadCalls()).toHaveLength(1);
    });

    it('reloads after a committed reset even when the success dialog fails', async () => {
      askMock.mockResolvedValue(true);
      messageMock.mockRejectedValueOnce(new Error('dialog closed'));

      await clickReset();

      expect(resetCalls()).toHaveLength(1);
      expect(messageMock).toHaveBeenCalledTimes(1);
      expect(messageMock.mock.calls[0][0]).toBe(advanced().resetAllSuccess);
      expect(reloadCalls()).toHaveLength(1);
    });

    it.each([
      ['ko', '계속 적용'],
      ['en', 'stay in effect'],
    ] as const)('tells in %s that config.yaml settings stay in effect', (language, text) => {
      const advancedMessages = getMessages(language).settings.advanced;
      for (const message of [advancedMessages.confirmResetAll, advancedMessages.dangerZone.resetAllDescription]) {
        expect(message).toContain('config.yaml');
        expect(message).toContain(text);
      }
    });

    // One entry per data group the reset deletes, plus config.yaml, which it keeps.
    it.each([
      [
        'ko',
        ['작품', '번역 캐시', '고유명사 사전', '관심작품', 'API 로그', 'API 키', 'ChatGPT 로그인', 'URL', 'config.yaml'],
      ],
      [
        'en',
        ['Novels', 'Translation cache', 'proper noun dictionaries', 'Watchlist', 'API logs', 'API keys', 'ChatGPT sign-in', 'URL', 'config.yaml'],
      ],
    ] as const)('names every reset data group in the %s confirmation', (language, groups) => {
      const confirmation = getMessages(language).settings.advanced.confirmResetAll;
      for (const group of groups) {
        expect(confirmation).toContain(group);
      }
    });

    it.each([
      ['ko', '삭제되지 않았습니다'],
      ['en', 'was not deleted'],
    ] as const)('tells in %s that a failed reset kept the data', (language, keptText) => {
      const failure = getMessages(language).settings.advanced.resetAllFailed('db locked');
      expect(failure).toContain('db locked');
      expect(failure).toContain(keptText);
      expect(failure).toContain('ChatGPT');
    });
  });
});
