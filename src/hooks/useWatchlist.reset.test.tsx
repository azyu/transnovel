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

function WatchlistHarness() {
  const watchlist = useWatchlist();
  useEffect(() => {
    addWatchlistItem = watchlist.addWatchlistItem;
  }, [watchlist.addWatchlistItem]);
  return null;
}

describe('addWatchlistItem during Reset All', () => {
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

  it('refuses to add a work while a reset runs', async () => {
    await suspendForResetAll();

    await expect(addWatchlistItem?.('https://ncode.syosetu.com/n1234ab/')).rejects.toThrow();
    expect(vi.mocked(invoke).mock.calls.map(([command]) => command)).not.toContain('add_watchlist_item');
  });
});
