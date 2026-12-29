import { act, useEffect } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { useSeriesStore } from '../stores/seriesStore';
import { useUIStore } from '../stores/uiStore';
import type { WatchlistEpisode, WatchlistItem } from '../types';
import { useTranslation } from './useTranslation';

vi.mock('../platform/runtime', () => ({ isWeb: true }));

const work = (novelId: string): WatchlistItem => ({
  site: 'kakuyomu', novelId, workUrl: `https://kakuyomu.jp/works/${novelId}`,
  title: `Work ${novelId}`, author: null, lastKnownChapter: 1, newEpisodeCount: 0,
  lastCheckedAt: null, lastCheckStatus: 'ok', lastCheckError: null,
});
const episode = (episodeId: string, chapterNumber: number, isNew: boolean): WatchlistEpisode => ({
  episodeId, chapterNumber, chapterUrl: `https://kakuyomu.jp/works/42/episodes/${episodeId}`,
  title: `Episode ${episodeId}`, isNew, isViewed: false, publishedAt: null, revisedAt: null,
});

let container: HTMLDivElement;
let root: Root;
let hook: ReturnType<typeof useTranslation>;

const Harness = () => {
  const translation = useTranslation();
  useEffect(() => {
    hook = translation;
  });
  return null;
};

beforeEach(() => {
  container = document.createElement('div');
  document.body.append(container);
  root = createRoot(container);
  useUIStore.setState({ toast: null });
});

afterEach(async () => {
  await act(async () => root.unmount());
  container.remove();
  vi.unstubAllGlobals();
});

it.each([
  ['parseChapter', 'https://kakuyomu.jp/works/42/episodes/101'],
  ['parseAndTranslate', 'https://kakuyomu.jp/works/42/episodes/101'],
  ['parseChapter', 'https://kakuyomu.jp/works/42/episodes/101/?from=/works/4#body'],
  ['parseChapter', 'https://kakuyomu.jp/works/42'],
  ['parseChapter', 'https://kakuyomu.jp/works/42?order=/works/421'],
  ['parseChapter', ' HTTPS://KAKUYOMU.JP:443/works/42/'],
] as const)('shows the stored catalog in the browser after a failed body fetch (%s %s)', async (load, url) => {
  const saved = [episode('102', 1, true), episode('101', 2, false)];
  const sent: Array<Record<string, unknown>> = [];
  vi.stubGlobal('fetch', vi.fn(async (_url: string, options: RequestInit) => {
    const request = JSON.parse(String(options.body));
    sent.push(request);
    if (request.command === 'parse_chapter') {
      return new Response('Body unavailable', { status: 500, headers: { 'Content-Type': 'text/plain' } });
    }
    if (request.command === 'list_watchlist_items') {
      return Response.json([work('4'), work('421'), { ...work('42'), lastKnownChapter: 2, newEpisodeCount: 1 }]);
    }
    if (request.command === 'get_watchlist_episodes') return Response.json(saved);
    return new Response('Unknown command', { status: 400, headers: { 'Content-Type': 'text/plain' } });
  }));
  useSeriesStore.setState({
    watchlistItems: [work('4'), work('421'), work('42')], watchlistBadgeCount: 0,
    selectedWatchlistNovelId: 'kakuyomu:42', watchlistEpisodes: [episode('101', 1, false)],
  });

  await act(async () => root.render(<Harness />));
  await act(async () => hook[load](url));

  await vi.waitFor(() => expect(useSeriesStore.getState().watchlistEpisodes).toEqual(saved));
  expect(useSeriesStore.getState().watchlistBadgeCount).toBe(1);
  expect(useUIStore.getState().toast?.detail).toBe('Body unavailable');
  expect(sent).toEqual([
    { command: 'parse_chapter', url },
    { command: 'list_watchlist_items' },
    { command: 'get_watchlist_episodes', site: 'kakuyomu', novelId: '42' },
  ]);
});
