import { create } from 'zustand';
import type {
  NovelMetadata,
  Chapter,
  TranslationProgress,
  WatchlistEpisode,
  WatchlistItem,
} from '../types';
import { getWatchlistItemKey } from '../utils/watchlist';

interface SeriesState {
  novelMetadata: NovelMetadata | null;
  setNovelMetadata: (metadata: NovelMetadata | null) => void;

  chapterList: Chapter[];
  setChapterList: (chapters: Chapter[]) => void;
  updateChapterStatus: (chapterNum: number, status: 'pending' | 'completed') => void;

  batchProgress: TranslationProgress | null;
  setBatchProgress: (progress: TranslationProgress | null) => void;
  updateBatchProgress: (update: Partial<TranslationProgress>) => void;

  watchlistItems: WatchlistItem[];
  setWatchlistItems: (
    items: WatchlistItem[],
    selection?: Pick<SeriesState, 'selectedWatchlistNovelId' | 'watchlistEpisodes'>,
  ) => void;
  removeWatchlistItem: (site: string, novelId: string) => void;
  reorderWatchlistItems: (orderedKeys: string[]) => void;
  selectedWatchlistNovelId: string | null;
  setSelectedWatchlistNovelId: (novelId: string | null, episodes?: WatchlistEpisode[]) => void;
  watchlistEpisodes: WatchlistEpisode[];
  setWatchlistEpisodes: (episodes: WatchlistEpisode[]) => void;
  markWatchlistEpisodeViewed: (
    site: string,
    novelId: string,
    chapterNumber: number,
    remainingNewEpisodeCount: number,
    episodeId?: string,
  ) => void;
  isRefreshingWatchlist: boolean;
  setIsRefreshingWatchlist: (value: boolean) => void;
  watchlistLoaded: boolean;
  setWatchlistLoaded: (value: boolean) => void;
  watchlistError: string | null;
  setWatchlistError: (value: string | null) => void;
  watchlistBadgeCount: number;
}

const countWatchlistBadgeItems = (items: WatchlistItem[]): number =>
  items.filter((item) => item.newEpisodeCount > 0).length;

export const useSeriesStore = create<SeriesState>((set) => ({
  novelMetadata: null,
  setNovelMetadata: (metadata) => set({ novelMetadata: metadata }),

  chapterList: [],
  setChapterList: (chapters) => set({ chapterList: chapters }),
  updateChapterStatus: (chapterNum, status) =>
    set((state) => ({
      chapterList: state.chapterList.map((ch) =>
        ch.number === chapterNum ? { ...ch, status } : ch
      ),
    })),

  batchProgress: null,
  setBatchProgress: (progress) => set({ batchProgress: progress }),
  updateBatchProgress: (update) =>
    set((state) => ({
      batchProgress: state.batchProgress ? { ...state.batchProgress, ...update } : null,
    })),

  watchlistItems: [],
  setWatchlistItems: (items, selection) =>
    set({
      ...selection,
      watchlistItems: items,
      watchlistBadgeCount: countWatchlistBadgeItems(items),
    }),

  removeWatchlistItem: (site, novelId) =>
    set((state) => {
      const itemKey = getWatchlistItemKey(site, novelId);
      const watchlistItems = state.watchlistItems.filter(
        (item) => getWatchlistItemKey(item) !== itemKey,
      );

      if (watchlistItems.length === state.watchlistItems.length) {
        return state;
      }

      const wasSelected = state.selectedWatchlistNovelId === itemKey;
      const wasImplicitlySelected =
        state.selectedWatchlistNovelId === null &&
        state.watchlistItems[0] !== undefined &&
        getWatchlistItemKey(state.watchlistItems[0]) === itemKey;
      const shouldClearEpisodes = wasSelected || wasImplicitlySelected;
      return {
        watchlistItems,
        watchlistBadgeCount: countWatchlistBadgeItems(watchlistItems),
        ...(shouldClearEpisodes
          ? {
              selectedWatchlistNovelId: null,
              watchlistEpisodes: [],
            }
          : {}),
      };
    }),

  // Applies only the order, so per-item state updated meanwhile (e.g. new-episode counts) is kept.
  reorderWatchlistItems: (orderedKeys) =>
    set((state) => {
      const rank = new Map(orderedKeys.map((key, index) => [key, index]));
      const watchlistItems = [...state.watchlistItems].sort(
        (left, right) =>
          (rank.get(getWatchlistItemKey(left)) ?? orderedKeys.length) -
          (rank.get(getWatchlistItemKey(right)) ?? orderedKeys.length),
      );
      return { watchlistItems };
    }),

  selectedWatchlistNovelId: null,
  setSelectedWatchlistNovelId: (novelId, episodes = []) =>
    set({ selectedWatchlistNovelId: novelId, watchlistEpisodes: episodes }),
  watchlistEpisodes: [],
  setWatchlistEpisodes: (episodes) => set({ watchlistEpisodes: episodes }),
  markWatchlistEpisodeViewed: (site, novelId, chapterNumber, remainingNewEpisodeCount, episodeId) =>
    set((state) => {
      const itemKey = getWatchlistItemKey(site, novelId);
      const shouldUpdateSelectedEpisodes = state.selectedWatchlistNovelId === itemKey;

      const watchlistEpisodes = shouldUpdateSelectedEpisodes
        ? state.watchlistEpisodes.map((episode) => {
            const matches = site === 'kakuyomu'
              ? episodeId && episode.episodeId === episodeId
              : episode.chapterNumber === chapterNumber;
            if (!matches) {
              return episode;
            }

            return { ...episode, isNew: false, isViewed: true };
          })
        : state.watchlistEpisodes;

      const watchlistItems = state.watchlistItems.map((item) => {
        if (item.site !== site || item.novelId !== novelId) {
          return item;
        }

        return {
          ...item,
          newEpisodeCount: remainingNewEpisodeCount,
        };
      });

      return {
        watchlistEpisodes,
        watchlistItems,
        watchlistBadgeCount: countWatchlistBadgeItems(watchlistItems),
      };
    }),
  isRefreshingWatchlist: false,
  setIsRefreshingWatchlist: (value) => set({ isRefreshingWatchlist: value }),
  watchlistLoaded: false,
  setWatchlistLoaded: (value) => set({ watchlistLoaded: value }),
  watchlistError: null,
  setWatchlistError: (value) => set({ watchlistError: value }),
  watchlistBadgeCount: 0,
}));
