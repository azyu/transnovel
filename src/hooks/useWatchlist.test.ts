import { describe, expect, it, vi } from 'vitest';
import { invoke } from '@tauri-apps/api/core';
import {
  loadWatchlistEpisodesFlow,
  loadWatchlistOnStartupFlow,
  moveWatchlistItemFlow,
  refreshWatchlistFlow,
  syncKakuyomuWatchlist,
} from './useWatchlist';
import { useSeriesStore } from '../stores/seriesStore';
import type { WatchlistEpisode, WatchlistItem } from '../types';
import { getWatchlistItemKey } from '../utils/watchlist';

vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn() }));

const kakuyomuWork: WatchlistItem = {
  site: 'kakuyomu',
  novelId: '123',
  workUrl: 'https://kakuyomu.jp/works/123',
  title: 'Work',
  author: null,
  lastKnownChapter: 3,
  lastCheckedAt: null,
  lastCheckStatus: 'ok',
  lastCheckError: null,
  newEpisodeCount: 0,
};

const kakuyomuEpisode = (chapterNumber: number): WatchlistEpisode => ({
  episodeId: '456',
  chapterNumber,
  chapterUrl: `${kakuyomuWork.workUrl}/episodes/456`,
  title: 'Episode',
  isNew: false,
  isViewed: true,
  publishedAt: null,
  revisedAt: null,
});

function createDeferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((accept) => {
    resolve = accept;
  });
  return { promise, resolve };
}

describe('loadWatchlistOnStartupFlow', () => {
  it('loads items first and then applies background refresh results', async () => {
    const invokeMock = vi.fn(async (command: string) => {
      if (command === 'list_watchlist_items') {
        return [
          {
            novelId: 'n3645ly',
            title: '작품',
            site: 'syosetu',
            workUrl: 'https://ncode.syosetu.com/n3645ly/',
            author: null,
            lastKnownChapter: 2,
            lastCheckedAt: null,
            lastCheckStatus: 'ok',
            lastCheckError: null,
            newEpisodeCount: 0,
          },
        ];
      }

      if (command === 'refresh_watchlist') {
        return [
          {
            novelId: 'n3645ly',
            title: '작품',
            site: 'syosetu',
            workUrl: 'https://ncode.syosetu.com/n3645ly/',
            author: null,
            lastKnownChapter: 3,
            lastCheckedAt: '2026-04-08 23:00:00',
            lastCheckStatus: 'ok',
            lastCheckError: null,
            newEpisodeCount: 1,
          },
        ];
      }

      return [];
    });

    useSeriesStore.setState({
      watchlistItems: [],
      selectedWatchlistNovelId: null,
      watchlistEpisodes: [],
      isRefreshingWatchlist: false,
      watchlistLoaded: false,
      watchlistError: null,
      watchlistBadgeCount: 0,
    });

    await loadWatchlistOnStartupFlow(invokeMock as never, {
      setWatchlistItems: useSeriesStore.getState().setWatchlistItems,
      setWatchlistLoaded: useSeriesStore.getState().setWatchlistLoaded,
      setIsRefreshingWatchlist: useSeriesStore.getState().setIsRefreshingWatchlist,
      setWatchlistError: useSeriesStore.getState().setWatchlistError,
    });

    expect(invokeMock).toHaveBeenCalledWith('list_watchlist_items');
    expect(invokeMock).toHaveBeenCalledWith('refresh_watchlist');
    expect(invokeMock).toHaveBeenCalledTimes(2);
    expect(useSeriesStore.getState().watchlistLoaded).toBe(true);
    expect(useSeriesStore.getState().watchlistBadgeCount).toBe(1);
    expect(useSeriesStore.getState().watchlistItems[0]?.lastKnownChapter).toBe(3);
    expect(useSeriesStore.getState().isRefreshingWatchlist).toBe(false);
  });

  it('preserves a later selection when its episode load overlaps the startup reload', async () => {
    const oldEpisodes = [kakuyomuEpisode(2)];
    useSeriesStore.setState({
      watchlistItems: [kakuyomuWork],
      selectedWatchlistNovelId: getWatchlistItemKey(kakuyomuWork),
      watchlistEpisodes: oldEpisodes,
    });
    const { promise: reloadStarted, resolve: startReload } = createDeferred<void>();
    const { promise: reloadedEpisodes, resolve: finishReload } = createDeferred<WatchlistEpisode[]>();
    const startup = loadWatchlistOnStartupFlow(
      async <T,>(command: string) => {
        if (command === 'get_watchlist_episodes') {
          startReload();
          return await reloadedEpisodes as T;
        }
        return [{ ...kakuyomuWork }] as T;
      },
      useSeriesStore.getState(),
    );
    await reloadStarted;

    const { promise: nextEpisodes, resolve: finishSelection } = createDeferred<WatchlistEpisode[]>();
    const selection = loadWatchlistEpisodesFlow(
      async <T,>() => await nextEpisodes as T,
      useSeriesStore.getState(),
      'syosetu',
      'n1234ab',
    );
    finishReload([kakuyomuEpisode(3)]);
    await startup;
    expect(useSeriesStore.getState().selectedWatchlistNovelId).toBe(getWatchlistItemKey(kakuyomuWork));
    expect(useSeriesStore.getState().watchlistEpisodes).toEqual([kakuyomuEpisode(3)]);

    finishSelection([]);
    await selection;
    expect(useSeriesStore.getState().selectedWatchlistNovelId).toBe('syosetu:n1234ab');
    expect(useSeriesStore.getState().watchlistEpisodes).toEqual([]);
  });

  it('reloads the new order without losing a viewed update during the startup episode request', async () => {
    const unreadEpisode = { ...kakuyomuEpisode(2), isNew: true, isViewed: false };
    useSeriesStore.setState({
      watchlistItems: [kakuyomuWork],
      selectedWatchlistNovelId: getWatchlistItemKey(kakuyomuWork),
      watchlistEpisodes: [unreadEpisode],
    });
    const { promise: reloadStarted, resolve: startReload } = createDeferred<void>();
    const { promise: staleEpisodes, resolve: finishFirstReload } = createDeferred<WatchlistEpisode[]>();
    const getEpisodes = vi.fn()
      .mockImplementationOnce(() => {
        startReload();
        return staleEpisodes;
      })
      .mockResolvedValueOnce([kakuyomuEpisode(3)]);
    const startup = loadWatchlistOnStartupFlow(
      async <T,>(command: string) =>
        (command === 'get_watchlist_episodes' ? await getEpisodes() : [{ ...kakuyomuWork }]) as T,
      useSeriesStore.getState(),
    );
    await reloadStarted;

    useSeriesStore.getState().markWatchlistEpisodeViewed(
      kakuyomuWork.site,
      kakuyomuWork.novelId,
      3,
      0,
      unreadEpisode.episodeId,
    );
    finishFirstReload([{ ...unreadEpisode, chapterNumber: 3 }]);
    await startup;

    expect(useSeriesStore.getState().watchlistEpisodes).toEqual([kakuyomuEpisode(3)]);
    expect(getEpisodes).toHaveBeenCalledTimes(2);
  });
});

describe('loadWatchlistEpisodesFlow', () => {
  it('keeps a pending sequential-site read without an extra reload on startup', async () => {
    const item = {
      ...kakuyomuWork, site: 'syosetu', novelId: 'n1234ab', workUrl: 'https://ncode.syosetu.com/n1234ab/',
    };
    useSeriesStore.setState({
      watchlistItems: [item],
      selectedWatchlistNovelId: getWatchlistItemKey(item),
      watchlistEpisodes: [],
    });
    const { promise, resolve } = createDeferred<WatchlistEpisode[]>();
    const read = vi.fn().mockReturnValue(promise);
    const selection = loadWatchlistEpisodesFlow(read, useSeriesStore.getState(), item.site, item.novelId);
    const startup = vi.fn().mockResolvedValue([item]);
    await loadWatchlistOnStartupFlow(startup, useSeriesStore.getState());
    resolve([]);
    await selection;

    expect(startup.mock.calls.map(([command]) => command)).toEqual(['list_watchlist_items', 'refresh_watchlist']);
    expect(read).toHaveBeenCalledTimes(1);
  });

  it('retries an older Kakuyomu response that arrives after startup refresh', async () => {
    useSeriesStore.setState({
      watchlistItems: [],
      selectedWatchlistNovelId: null,
      watchlistEpisodes: [],
    });
    const { promise: oldEpisodes, resolve: finishOldLoad } = createDeferred<WatchlistEpisode[]>();
    const invoke = vi.fn()
      .mockReturnValueOnce(oldEpisodes)
      .mockResolvedValueOnce([kakuyomuEpisode(3)]);
    const selection = loadWatchlistEpisodesFlow(
      invoke,
      useSeriesStore.getState(),
      kakuyomuWork.site,
      kakuyomuWork.novelId,
    );

    await loadWatchlistOnStartupFlow(
      async <T,>() => [kakuyomuWork] as T,
      useSeriesStore.getState(),
    );
    finishOldLoad([kakuyomuEpisode(2)]);
    await selection;

    expect(invoke).toHaveBeenCalledTimes(2);
    expect(useSeriesStore.getState().watchlistEpisodes).toEqual([kakuyomuEpisode(3)]);
  });

  it('ignores a late selection from an earlier screen even without a local guard', async () => {
    const { promise, resolve } = createDeferred<WatchlistEpisode[]>();
    const old = loadWatchlistEpisodesFlow(
      async <T,>() => await promise as T,
      useSeriesStore.getState(),
      'kakuyomu',
      '123',
    );
    await loadWatchlistEpisodesFlow(
      async <T,>() => [] as T,
      useSeriesStore.getState(),
      'syosetu',
      'n1234ab',
    );
    resolve([kakuyomuEpisode(3)]);
    await old;
    expect(useSeriesStore.getState().selectedWatchlistNovelId).toBe('syosetu:n1234ab');
    expect(useSeriesStore.getState().watchlistEpisodes).toEqual([]);
  });

  it('does not apply a stale response when shouldApply returns false', async () => {
    const invokeMock = vi.fn(async () => [
      {
        chapterNumber: 2,
        chapterUrl: 'https://ncode.syosetu.com/n9999zz/2/',
        title: '2화',
        isNew: true,
        isViewed: false,
        publishedAt: null,
        revisedAt: null,
      },
    ]);

    useSeriesStore.setState({
      watchlistItems: [],
      selectedWatchlistNovelId: 'syosetu:n1234ab',
      watchlistEpisodes: [
        {
          chapterNumber: 1,
          chapterUrl: 'https://ncode.syosetu.com/n1234ab/1/',
          title: '1화',
          isNew: false,
          isViewed: true,
          publishedAt: null,
          revisedAt: null,
        },
      ],
      isRefreshingWatchlist: false,
      watchlistLoaded: true,
      watchlistError: null,
      watchlistBadgeCount: 0,
    });

    const episodes = await loadWatchlistEpisodesFlow(
      invokeMock as never,
      useSeriesStore.getState(),
      'syosetu',
      'n9999zz',
      {
        shouldApply: () => false,
      },
    );

    expect(episodes).toHaveLength(1);
    expect(useSeriesStore.getState().selectedWatchlistNovelId).toBe('syosetu:n1234ab');
    expect(useSeriesStore.getState().watchlistEpisodes).toEqual([
      {
        chapterNumber: 1,
        chapterUrl: 'https://ncode.syosetu.com/n1234ab/1/',
        title: '1화',
        isNew: false,
        isViewed: true,
        publishedAt: null,
        revisedAt: null,
      },
    ]);
  });

  it('applies episodes when shouldApply returns true', async () => {
    const invokeMock = vi.fn(async () => [
      {
        chapterNumber: 2,
        chapterUrl: 'https://ncode.syosetu.com/n9999zz/2/',
        title: '2화',
        isNew: true,
        isViewed: false,
        publishedAt: null,
        revisedAt: null,
      },
    ]);

    useSeriesStore.setState({
      watchlistItems: [],
      selectedWatchlistNovelId: null,
      watchlistEpisodes: [],
      isRefreshingWatchlist: false,
      watchlistLoaded: true,
      watchlistError: null,
      watchlistBadgeCount: 0,
    });

    await loadWatchlistEpisodesFlow(
      invokeMock as never,
      useSeriesStore.getState(),
      'syosetu',
      'n9999zz',
      {
        shouldApply: () => true,
      },
    );

    expect(useSeriesStore.getState().selectedWatchlistNovelId).toBe(getWatchlistItemKey('syosetu', 'n9999zz'));
    expect(useSeriesStore.getState().watchlistEpisodes).toEqual([
      {
        chapterNumber: 2,
        chapterUrl: 'https://ncode.syosetu.com/n9999zz/2/',
        title: '2화',
        isNew: true,
        isViewed: false,
        publishedAt: null,
        revisedAt: null,
      },
    ]);
  });
});

describe('syncKakuyomuWatchlist', () => {
  it.each(['selection', 'removal', 'view'])('does not undo a newer %s while reading the stored catalog', async (change) => {
    const other = { ...kakuyomuWork, novelId: '789' };
    const unread = { ...kakuyomuWork, newEpisodeCount: 1 };
    const state = useSeriesStore.getState();
    state.setWatchlistItems([unread, other]);
    state.setSelectedWatchlistNovelId('kakuyomu:123', [{ ...kakuyomuEpisode(2), isViewed: false, isNew: true }]);
    const next = [kakuyomuEpisode(1)];
    await vi.mocked(invoke).withImplementation(async (command) => {
      if (command === 'list_watchlist_items') {
        if (change === 'removal') state.removeWatchlistItem('kakuyomu', '123');
        if (change === 'view') state.markWatchlistEpisodeViewed('kakuyomu', '123', 3, 0, '456');
        return [unread, other];
      }
      state.setSelectedWatchlistNovelId('kakuyomu:789', next);
      return [kakuyomuEpisode(3)];
    }, async () => { await syncKakuyomuWatchlist('123'); });

    const current = useSeriesStore.getState();
    if (change === 'removal') {
      expect(current.watchlistItems).toEqual([other]);
      expect(current.selectedWatchlistNovelId).toBeNull();
      expect(current.watchlistEpisodes).toEqual([]);
    } else if (change === 'selection') {
      expect(current.selectedWatchlistNovelId).toBe('kakuyomu:789');
      expect(current.watchlistEpisodes).toBe(next);
    } else {
      expect(current.watchlistBadgeCount).toBe(0);
      expect(current.watchlistEpisodes[0].isViewed).toBe(true);
    }
  });
});

describe('refreshWatchlistFlow', () => {
  it.each(['startup', 'manual'])('keeps a viewed badge when the %s snapshot arrives late', async (source) => {
    const unread = { ...kakuyomuWork, newEpisodeCount: 1 };
    const viewed = { ...kakuyomuWork, lastKnownChapter: 4 };
    const actions = { ...useSeriesStore.getState(), showError: vi.fn() };
    actions.setWatchlistItems([unread]);
    actions.setSelectedWatchlistNovelId('kakuyomu:123', [{ ...kakuyomuEpisode(2), isNew: true, isViewed: false }]);
    let marked = false;
    const invoke = async <T,>(command: string) => {
      if (command === 'list_watchlist_items') return [marked ? viewed : unread] as T;
      if (command === 'get_watchlist_episodes') return [kakuyomuEpisode(4)] as T;
      expect(command).toBe('refresh_watchlist');
      expect(marked).toBe(false);
      // The final SELECT preceded the view, but IPC delivered it afterwards.
      marked = true;
      actions.markWatchlistEpisodeViewed('kakuyomu', '123', 4, 0, '456');
      return [{ ...viewed, newEpisodeCount: 1 }] as T;
    };

    if (source === 'startup') await loadWatchlistOnStartupFlow(invoke, actions);
    else await refreshWatchlistFlow(invoke, actions);

    const state = useSeriesStore.getState();
    expect(state.watchlistItems).toEqual([viewed]);
    expect(state.watchlistBadgeCount).toBe(0);
    expect(state.watchlistEpisodes).toEqual([kakuyomuEpisode(4)]);
  });

  it('does not apply refreshed items when shouldApply returns false', async () => {
    const invokeMock = vi.fn(async () => [
      {
        novelId: 'n9999zz',
        title: '새 작품',
        site: 'syosetu',
        workUrl: 'https://ncode.syosetu.com/n9999zz/',
        author: null,
        lastKnownChapter: 4,
        lastCheckedAt: '2026-04-11 10:00:00',
        lastCheckStatus: 'ok',
        lastCheckError: null,
        newEpisodeCount: 2,
      },
    ]);

    useSeriesStore.setState({
      watchlistItems: [
        {
          novelId: 'n1234ab',
          title: '기존 작품',
          site: 'syosetu',
          workUrl: 'https://ncode.syosetu.com/n1234ab/',
          author: null,
          lastKnownChapter: 1,
          lastCheckedAt: null,
          lastCheckStatus: 'ok',
          lastCheckError: null,
          newEpisodeCount: 0,
        },
      ],
      selectedWatchlistNovelId: 'syosetu:n1234ab',
      watchlistEpisodes: [],
      isRefreshingWatchlist: false,
      watchlistLoaded: true,
      watchlistError: null,
      watchlistBadgeCount: 0,
    });

    await refreshWatchlistFlow(
      invokeMock as never,
      {
        setWatchlistItems: useSeriesStore.getState().setWatchlistItems,
        setIsRefreshingWatchlist: useSeriesStore.getState().setIsRefreshingWatchlist,
        setWatchlistError: useSeriesStore.getState().setWatchlistError,
        showError: vi.fn(),
      },
      {
        shouldApply: () => false,
      },
    );

    expect(useSeriesStore.getState().watchlistItems).toEqual([
      {
        novelId: 'n1234ab',
        title: '기존 작품',
        site: 'syosetu',
        workUrl: 'https://ncode.syosetu.com/n1234ab/',
        author: null,
        lastKnownChapter: 1,
        lastCheckedAt: null,
        lastCheckStatus: 'ok',
        lastCheckError: null,
        newEpisodeCount: 0,
      },
    ]);
    expect(useSeriesStore.getState().isRefreshingWatchlist).toBe(false);
  });
});

describe('moveWatchlistItemFlow', () => {
  it('applies only the returned order and keeps newer per-item state', async () => {
    const makeItem = (novelId: string, newEpisodeCount: number) => ({
      site: 'syosetu',
      workUrl: `https://ncode.syosetu.com/${novelId}/`,
      novelId,
      title: novelId,
      author: null,
      lastKnownChapter: 1,
      lastCheckedAt: null,
      lastCheckStatus: 'ok',
      lastCheckError: null,
      newEpisodeCount,
    });
    useSeriesStore.getState().setWatchlistItems([makeItem('a', 0), makeItem('b', 0)]);
    // The response carries a stale count for b; the store already has a newer value.
    const invokeMock = vi.fn(async () => {
      useSeriesStore.getState().setWatchlistItems([makeItem('a', 0), makeItem('b', 3)]);
      return [makeItem('b', 0), makeItem('a', 0)];
    });

    await moveWatchlistItemFlow(
      invokeMock as never,
      { reorderWatchlistItems: useSeriesStore.getState().reorderWatchlistItems },
      'syosetu',
      'b',
      'up',
    );

    expect(invokeMock).toHaveBeenCalledWith('move_watchlist_item', {
      site: 'syosetu',
      novelId: 'b',
      direction: 'up',
    });
    const items = useSeriesStore.getState().watchlistItems;
    expect(items.map((item) => item.novelId)).toEqual(['b', 'a']);
    expect(items[0].newEpisodeCount).toBe(3);
  });
});
