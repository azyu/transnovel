import { act, createElement, useEffect } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { invoke } from '@tauri-apps/api/core';
import { useWatchlist } from './useWatchlist';
import { resumeAfterResetAll, suspendForResetAll } from '../utils/resetAllGate';

vi.mock('@tauri-apps/api/core', () => ({
  invoke: vi.fn(async () => []),
}));

let addWatchlistItem: ((url: string) => Promise<unknown>) | null = null;
let refreshWatchlist: ReturnType<typeof useWatchlist>['refreshWatchlist'];
let loadWatchlistOnStartup: ReturnType<typeof useWatchlist>['loadWatchlistOnStartup'];

function WatchlistHarness() {
  const watchlist = useWatchlist();
  useEffect(() => {
    addWatchlistItem = watchlist.addWatchlistItem;
    refreshWatchlist = watchlist.refreshWatchlist;
    loadWatchlistOnStartup = watchlist.loadWatchlistOnStartup;
  }, [watchlist.addWatchlistItem, watchlist.refreshWatchlist, watchlist.loadWatchlistOnStartup]);
  return null;
}

describe('watchlist writes during Reset All', () => {
  let container: HTMLDivElement;
  let root: Root;

  beforeEach(async () => {
    container = document.createElement('div');
    document.body.appendChild(container);
    root = createRoot(container);
    await act(async () => {
      root.render(createElement(WatchlistHarness));
    });
  });

  afterEach(() => {
    act(() => {
      root.unmount();
    });
    container.remove();
    resumeAfterResetAll();
    vi.clearAllMocks();
  });

  it('refuses startup and manual catalog refreshes while a reset runs', async () => {
    await suspendForResetAll();
    await loadWatchlistOnStartup();
    await refreshWatchlist();
    expect(vi.mocked(invoke).mock.calls.map(([command]) => command)).not.toContain('refresh_watchlist');
  });

  it('waits for a catalog refresh already writing episode order before resetting', async () => {
    let finishRefresh!: () => void;
    vi.mocked(invoke).mockReturnValueOnce(new Promise((resolve) => {
      finishRefresh = () => resolve([]);
    }));
    const refresh = refreshWatchlist();
    await vi.waitFor(() => expect(invoke).toHaveBeenCalledWith('refresh_watchlist'));

    let drained = false;
    const reset = suspendForResetAll().then(() => { drained = true; });
    await Promise.resolve();
    const waitedForRefresh = !drained;
    finishRefresh();
    await Promise.all([refresh, reset]);
    expect(waitedForRefresh).toBe(true);
    expect(drained).toBe(true);
  });

  it('refuses to add a work while a reset runs', async () => {
    await suspendForResetAll();

    await expect(addWatchlistItem?.('https://ncode.syosetu.com/n1234ab/')).rejects.toThrow();
    expect(vi.mocked(invoke).mock.calls.map(([command]) => command)).not.toContain('add_watchlist_item');
  });
});
