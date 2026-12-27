import { useCallback } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { useSeriesStore } from '../stores/seriesStore';
import { useUIStore } from '../stores/uiStore';
import type { WatchlistEpisode, WatchlistItem, WatchlistMoveDirection } from '../types';
import { getMessages } from '../i18n';
import { getWatchlistItemKey } from '../utils/watchlist';
import { isResetAllRunning, resetSensitiveInvoke, runResetSensitive } from '../utils/resetAllGate';

let watchlistMutationQueue: Promise<void> = Promise.resolve();
let catalogRefreshRevision = 0;
let lastManualRefreshRevision = 0;
let episodeSelectionRequestId = 0;

const enqueueWatchlistMutation = <T>(operation: () => Promise<T>): Promise<T> => {
  const next = watchlistMutationQueue.then(operation);
  watchlistMutationQueue = next.then(
    () => undefined,
    () => undefined,
  );
  return next;
};

type ApplyGuardOptions = {
  shouldApply?: () => boolean;
};

type EpisodeLoadOptions = ApplyGuardOptions & {
  implicit?: boolean;
};

const reloadSelectedEpisodes = async (
  invokeFn: typeof invoke,
  items: WatchlistItem[],
  source: 'startup' | 'manual' | 'chapter',
  shouldApply?: () => boolean,
) => {
  let state = useSeriesStore.getState();
  const selectedKey = state.selectedWatchlistNovelId;
  const item = items.find((entry) => getWatchlistItemKey(entry) === selectedKey);
  if (!item) return;
  if (source === 'startup' && (item.site !== 'kakuyomu' || item.lastCheckStatus !== 'ok')) return;

  // A pending choice can fail or be cancelled. Refresh the displayed work until it actually changes.
  while (true) {
    const previousEpisodes = state.watchlistEpisodes;
    const episodes = await invokeFn<WatchlistEpisode[]>('get_watchlist_episodes', {
      site: item.site,
      novelId: item.novelId,
    });
    state = useSeriesStore.getState();
    if (state.selectedWatchlistNovelId !== selectedKey || shouldApply?.() === false) return;
    if (state.watchlistEpisodes === previousEpisodes) {
      state.setWatchlistEpisodes(episodes);
      return;
    }
    // Read again if a viewed update landed while fetching the new order.
  }
};

export const syncKakuyomuWatchlist = (novelId: string) => enqueueWatchlistMutation(async () => {
  const key = getWatchlistItemKey('kakuyomu', novelId);
  const matches = (item: WatchlistItem) => getWatchlistItemKey(item) === key;
  const watched = useSeriesStore.getState().watchlistItems.find(matches);
  if (!watched || isResetAllRunning()) return;

  catalogRefreshRevision += 1;
  try {
    const items = await invoke<WatchlistItem[]>('list_watchlist_items');
    const saved = items.find(matches);
    const state = useSeriesStore.getState();
    if (!saved || !state.watchlistItems.includes(watched) || isResetAllRunning()) return;
    state.setWatchlistItems(state.watchlistItems.map((item) => item === watched ? saved : item));
    await reloadSelectedEpisodes(invoke, [saved], 'chapter', () => !isResetAllRunning());
  } catch (error) {
    useSeriesStore.getState().setWatchlistError(error instanceof Error ? error.message : String(error));
  }
});

const refreshCatalog = async (
  invokeFn: typeof invoke,
  actions: Pick<ReturnType<typeof useSeriesStore.getState>, 'setWatchlistItems' | 'setWatchlistError'>,
  source: 'startup' | 'manual',
  shouldApply?: () => boolean,
) => {
  let previousItems = useSeriesStore.getState().watchlistItems;
  let items = await runResetSensitive(() => invokeFn<WatchlistItem[]>('refresh_watchlist'));
  catalogRefreshRevision += 1;
  if (source === 'manual') lastManualRefreshRevision = catalogRefreshRevision;

  // A view can commit after the refresh's final SELECT but before its response arrives.
  while (previousItems !== useSeriesStore.getState().watchlistItems) {
    if (shouldApply?.() === false) return items;
    previousItems = useSeriesStore.getState().watchlistItems;
    items = await invokeFn<WatchlistItem[]>('list_watchlist_items');
  }
  if (shouldApply?.() === false) return items;

  actions.setWatchlistItems(items);
  actions.setWatchlistError(null);
  await reloadSelectedEpisodes(invokeFn, items, source, shouldApply);
  return items;
};

export const loadWatchlistOnStartupFlow = async (
  invokeFn: typeof invoke,
  actions: {
    setWatchlistItems: (items: WatchlistItem[]) => void;
    setWatchlistLoaded: (value: boolean) => void;
    setIsRefreshingWatchlist: (value: boolean) => void;
    setWatchlistError: (value: string | null) => void;
  },
) => enqueueWatchlistMutation(async () => {
  const { setWatchlistItems, setWatchlistLoaded, setIsRefreshingWatchlist, setWatchlistError } = actions;

  const items = await invokeFn<WatchlistItem[]>('list_watchlist_items');
  setWatchlistItems(items);
  setWatchlistLoaded(true);
  setWatchlistError(null);

  setIsRefreshingWatchlist(true);
  try {
    await refreshCatalog(invokeFn, actions, 'startup');
  } catch (error) {
    setWatchlistError(error instanceof Error ? error.message : String(error));
  } finally {
    setIsRefreshingWatchlist(false);
  }
});

export const loadWatchlistEpisodesFlow = async (
  invokeFn: typeof invoke,
  actions: {
    setSelectedWatchlistNovelId: (value: string, episodes: WatchlistEpisode[]) => void;
  },
  site: string,
  novelId: string,
  options?: EpisodeLoadOptions,
) => {
  // Opening the tab can supply a default, but cannot supersede a registration or a user choice.
  const requestId = options?.implicit ? episodeSelectionRequestId : ++episodeSelectionRequestId;
  let episodes: WatchlistEpisode[];
  let refreshRevision: number;
  // Manual refresh updates every site's list. Startup also reconciles Kakuyomu episode order.
  do {
    refreshRevision = catalogRefreshRevision;
    episodes = await invokeFn<WatchlistEpisode[]>('get_watchlist_episodes', { site, novelId });

    if (requestId !== episodeSelectionRequestId || options?.shouldApply?.() === false) {
      return episodes;
    }
  } while (
    refreshRevision < lastManualRefreshRevision ||
    (site === 'kakuyomu' && refreshRevision !== catalogRefreshRevision)
  );

  actions.setSelectedWatchlistNovelId(getWatchlistItemKey(site, novelId), episodes);
  return episodes;
};

export const refreshWatchlistFlow = async (
  invokeFn: typeof invoke,
  actions: {
    setWatchlistItems: (items: WatchlistItem[]) => void;
    setIsRefreshingWatchlist: (value: boolean) => void;
    setWatchlistError: (value: string | null) => void;
    showError: (message: string, detail?: string) => void;
  },
  options?: ApplyGuardOptions,
) => enqueueWatchlistMutation(async () => {
  const { setIsRefreshingWatchlist, setWatchlistError, showError } = actions;

  setIsRefreshingWatchlist(true);
  try {
    return await refreshCatalog(invokeFn, actions, 'manual', options?.shouldApply);
  } catch (error) {
    const message = error instanceof Error ? error.message : String(error);
    setWatchlistError(message);
    showError(getMessages(useUIStore.getState().language).series.refreshFailed, message);
    throw error;
  } finally {
    setIsRefreshingWatchlist(false);
  }
});

export const moveWatchlistItemFlow = (
  invokeFn: typeof invoke,
  actions: { reorderWatchlistItems: (orderedKeys: string[]) => void },
  site: string,
  novelId: string,
  direction: WatchlistMoveDirection,
) => enqueueWatchlistMutation(async () => {
  const items = await invokeFn<WatchlistItem[]>('move_watchlist_item', { site, novelId, direction });
  // Apply only the order so per-item state updated during the move is kept.
  actions.reorderWatchlistItems(items.map((item) => getWatchlistItemKey(item)));
});

export const useWatchlist = () => {
  const setWatchlistItems = useSeriesStore((s) => s.setWatchlistItems);
  const removeWatchlistItemFromStore = useSeriesStore((s) => s.removeWatchlistItem);
  const reorderWatchlistItems = useSeriesStore((s) => s.reorderWatchlistItems);
  const setSelectedWatchlistNovelId = useSeriesStore((s) => s.setSelectedWatchlistNovelId);
  const setIsRefreshingWatchlist = useSeriesStore((s) => s.setIsRefreshingWatchlist);
  const setWatchlistLoaded = useSeriesStore((s) => s.setWatchlistLoaded);
  const setWatchlistError = useSeriesStore((s) => s.setWatchlistError);
  const language = useUIStore((s) => s.language);
  const showToast = useUIStore((s) => s.showToast);
  const showError = useUIStore((s) => s.showError);

  const loadWatchlistOnStartup = useCallback(async () => {
    try {
      await loadWatchlistOnStartupFlow(invoke, {
        setWatchlistItems,
        setWatchlistLoaded,
        setIsRefreshingWatchlist,
        setWatchlistError,
      });
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      setWatchlistError(message);
      setWatchlistLoaded(true);
    }
  }, [setIsRefreshingWatchlist, setWatchlistError, setWatchlistItems, setWatchlistLoaded]);

  const refreshWatchlist = useCallback(async (options?: ApplyGuardOptions) => {
    try {
      return await refreshWatchlistFlow(
        invoke,
        {
          setWatchlistItems,
          setIsRefreshingWatchlist,
          setWatchlistError,
          showError,
        },
        options,
      );
    } catch {
      return null;
    }
  }, [setIsRefreshingWatchlist, setWatchlistError, setWatchlistItems, showError]);

  const addWatchlistItem = useCallback((url: string) => {
    const requestId = ++episodeSelectionRequestId;
    return enqueueWatchlistMutation(async () => {
      const item = await resetSensitiveInvoke<WatchlistItem>('add_watchlist_item', { url });
      const items = await invoke<WatchlistItem[]>('list_watchlist_items');
      const itemKey = getWatchlistItemKey(item);
      let episodes: WatchlistEpisode[] | undefined;
      try {
        if (
          requestId === episodeSelectionRequestId &&
          items.some((entry) => getWatchlistItemKey(entry) === itemKey)
        ) {
          episodes = await invoke<WatchlistEpisode[]>('get_watchlist_episodes', {
            site: item.site,
            novelId: item.novelId,
          });
        }
      } finally {
        // Publish the registration even if another selection won or the episode read failed.
        setWatchlistItems(
          items,
          episodes && requestId === episodeSelectionRequestId
            ? { selectedWatchlistNovelId: itemKey, watchlistEpisodes: episodes }
            : undefined,
        );
      }
      showToast(getMessages(language).series.addSuccess);
      return item;
    });
  }, [language, setWatchlistItems, showToast]);

  const removeWatchlistItem = useCallback(async (site: string, novelId: string) =>
    enqueueWatchlistMutation(async () => {
      await invoke('remove_watchlist_item', { site, novelId });
      removeWatchlistItemFromStore(site, novelId);
      showToast(getMessages(language).series.removeSuccess);
    }), [language, removeWatchlistItemFromStore, showToast]);

  const moveWatchlistItem = useCallback(async (
    site: string,
    novelId: string,
    direction: WatchlistMoveDirection,
  ) =>
    moveWatchlistItemFlow(invoke, { reorderWatchlistItems }, site, novelId, direction),
  [reorderWatchlistItems]);

  const loadWatchlistEpisodes = useCallback(async (
    site: string,
    novelId: string,
    options?: EpisodeLoadOptions,
  ) =>
    loadWatchlistEpisodesFlow(
      invoke,
      { setSelectedWatchlistNovelId },
      site,
      novelId,
      options,
    ), [setSelectedWatchlistNovelId]);
  return {
    addWatchlistItem,
    removeWatchlistItem,
    moveWatchlistItem,
    loadWatchlistEpisodes,
    loadWatchlistOnStartup,
    refreshWatchlist,
  };
};
