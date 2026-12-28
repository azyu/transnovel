import { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { invoke as invokeCommand } from '@tauri-apps/api/core';
import { loadWatchlistOnStartupFlow } from '../../hooks/useWatchlist';
import { messages } from '../../i18n';
import { useSeriesStore } from '../../stores/seriesStore';
import { useTranslationStore } from '../../stores/translationStore';
import { useUIStore } from '../../stores/uiStore';
import type { WatchlistEpisode, WatchlistItem } from '../../types';
import { TranslationView } from '../translation/TranslationView';
import { SeriesManager } from './SeriesManager';

const invokeMock = vi.fn<(command: string, args?: { novelId?: string }) => Promise<unknown>>();
const parseAndTranslate = vi.fn(async () => {});

vi.mock('@tauri-apps/api/core', () => ({
  invoke: (command: string, args?: { novelId?: string }) => invokeMock(command, args),
}));
vi.mock('../../hooks/useTranslation', async (importOriginal) => ({
  ...(await importOriginal<typeof import('../../hooks/useTranslation')>()),
  useTranslation: () => ({ parseAndTranslate }),
}));
vi.mock('../translation/UrlInput', () => ({ UrlInput: () => null }));

describe('watchlist selection across tabs', () => {
  let container: HTMLDivElement;
  let root: Root;
  const work = (novelId: string): WatchlistItem => ({
    site: 'kakuyomu', novelId, workUrl: 'https://kakuyomu.jp/works/' + novelId,
    title: 'Work ' + novelId, author: null, lastKnownChapter: 1, lastCheckedAt: null,
    lastCheckStatus: 'ok', lastCheckError: null, newEpisodeCount: 0,
  });
  const first = work('11');
  const added = work('22');
  const other = work('33');
  const syosetu = {
    ...other, site: 'syosetu', novelId: 'n1234ab', workUrl: 'https://ncode.syosetu.com/n1234ab/',
  };
  const chapters = (item: WatchlistItem): WatchlistEpisode[] => [1, 2].map((chapterNumber) => ({
    chapterNumber, chapterUrl: item.workUrl + chapterNumber + '/', title: 'Chapter ' + chapterNumber,
    isNew: chapterNumber === 2, isViewed: chapterNumber === 1, publishedAt: null, revisedAt: null,
  }));
  const episode = (item: WatchlistItem): WatchlistEpisode => ({
    chapterNumber: 1, episodeId: '99999999999999999999',
    chapterUrl: item.workUrl + '/episodes/99999999999999999999',
    title: 'Episode ' + item.novelId, isNew: false, isViewed: item === first,
    publishedAt: null, revisedAt: null,
  });
  const render = async (tab: 'series' | 'translation') => {
    await act(async () => {
      useUIStore.setState({ currentTab: tab });
      root.render(tab === 'series' ? <SeriesManager /> : <TranslationView />);
    });
  };
  const buttonWithText = (text: string) =>
    Array.from(container.querySelectorAll('button')).find((element) => element.textContent?.includes(text));
  const click = async (text: string) => {
    const button = buttonWithText(text);
    expect(button).toBeDefined();
    await act(async () => { button?.click(); });
  };
  const registerWork = async () => {
    const input = container.querySelector('form input') as HTMLInputElement;
    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')?.set?.call(input, added.workUrl);
      input.dispatchEvent(new Event('input', { bubbles: true }));
    });
    await act(async () => { container.querySelector('form')?.requestSubmit(); });
  };
  const episodeCalls = () => invokeMock.mock.calls.filter(([cmd]) => cmd === 'get_watchlist_episodes');
  const pause = () => {
    let resume!: () => void;
    const pending = new Promise<void>((resolve) => { resume = resolve; });
    return { pending, resume };
  };

  beforeEach(() => {
    container = document.createElement('div');
    document.body.appendChild(container);
    root = createRoot(container);
    useUIStore.setState({ language: 'ko', currentTab: 'series', toast: null });
    useSeriesStore.setState({
      watchlistLoaded: true, watchlistItems: [first, other],
      selectedWatchlistNovelId: null, watchlistEpisodes: [], watchlistBadgeCount: 0,
    });
    useTranslationStore.setState({
      chapter: {
        site: added.site, novelId: added.novelId, chapterNumber: 1,
        episodeId: episode(added).episodeId, sourceUrl: episode(added).chapterUrl,
        title: 'Episode', subtitle: '', novelTitle: added.title, contentHash: 'hash',
        prevUrl: null, nextUrl: null,
      },
    });
    invokeMock.mockImplementation(async (cmd, args) => {
      if (cmd === 'add_watchlist_item') return added;
      if (cmd === 'list_watchlist_items') return [added, ...useSeriesStore.getState().watchlistItems];
      if (cmd === 'get_watchlist_episodes') {
        const item = [first, added, other].find((item) => item.novelId === args?.novelId);
        if (!item) throw new Error('Unknown work');
        return [episode(item)];
      }
      return [];
    });
  });

  afterEach(() => {
    act(() => { root.unmount(); });
    container.remove();
    vi.clearAllMocks();
  });

  it.each([true, false])('shows the added work after remount with prior selection %s', async (prior) => {
    if (prior) {
      await render('series');
      expect(container.textContent).toContain('Episode 11');
    } else {
      useSeriesStore.setState({ watchlistItems: [] });
    }
    await render('translation');
    await click(messages.translation.addToWatchlist);
    await render('series');

    expect(useSeriesStore.getState().selectedWatchlistNovelId).toBe('kakuyomu:22');
    expect(useSeriesStore.getState().watchlistEpisodes).toEqual([episode(added)]);
    expect(container.textContent).not.toContain('Episode 11');
    await click('Episode 22');
    expect(parseAndTranslate).toHaveBeenCalledWith(episode(added).chapterUrl);
    expect(episodeCalls().filter(([, args]) => args?.novelId === '22')).toHaveLength(1);
  });

  it.each(['add_watchlist_item', 'get_watchlist_episodes'])(
    'keeps a later selection after remount when %s finishes last',
    async (delayedCommand) => {
      await render('series');
      await render('translation');
      const { pending, resume } = pause();
      const invoke = invokeMock.getMockImplementation()!;
      invokeMock.mockImplementation(async (cmd, args) => {
        if (cmd === delayedCommand && (!args?.novelId || args.novelId === added.novelId)) {
          await pending;
        }
        return invoke(cmd, args);
      });
      await click(messages.translation.addToWatchlist);
      await render('series');
      expect(container.textContent).toContain('Episode 11');
      await click('Work 33');
      await act(async () => { resume(); });

      expect(episodeCalls().filter(([, args]) => args?.novelId === added.novelId))
        .toHaveLength(delayedCommand === 'add_watchlist_item' ? 0 : 1);
      expect(useSeriesStore.getState().selectedWatchlistNovelId).toBe('kakuyomu:33');
      expect(useSeriesStore.getState().watchlistEpisodes).toEqual([episode(other)]);
      expect(useSeriesStore.getState().watchlistItems).toContainEqual(added);
    },
  );

  it.each(['first work', 'registration', 'explicit choice', 'failed choice'])(
    'opens the list during registration with no previous selection and finishes %s last',
    async (last) => {
      await render('translation');
      const registration = pause();
      const initialRead = pause();
      const explicitRead = pause();
      const hasChoice = last === 'explicit choice' || last === 'failed choice';
      const invoke = invokeMock.getMockImplementation()!;
      invokeMock.mockImplementation(async (cmd, args) => {
        if (cmd === 'add_watchlist_item') await registration.pending;
        if (cmd === 'get_watchlist_episodes' && args?.novelId === first.novelId) {
          await initialRead.pending;
        }
        if (cmd === 'get_watchlist_episodes' && args?.novelId === other.novelId) {
          await explicitRead.pending;
          if (last === 'failed choice') throw new Error('Could not load the selected work');
        }
        return invoke(cmd, args);
      });
      await click(messages.translation.addToWatchlist);
      await render('series');
      if (last === 'registration') await act(async () => { initialRead.resume(); });
      if (hasChoice) await click(other.title);
      await act(async () => { registration.resume(); });
      await act(async () => { initialRead.resume(); });
      const whileWaiting = useSeriesStore.getState().selectedWatchlistNovelId;
      if (hasChoice) {
        expect(whileWaiting).toBeNull();
        expect(episodeCalls().some(([, args]) => args?.novelId === added.novelId)).toBe(false);
      }
      await act(async () => { explicitRead.resume(); });
      if (last === 'failed choice') {
        expect(useUIStore.getState().toast?.detail).toBe('Could not load the selected work');
      }

      const expected = last === 'explicit choice' ? other : added;
      const state = useSeriesStore.getState();
      expect(state.watchlistItems).toContainEqual(added);
      expect(state.selectedWatchlistNovelId).toBe('kakuyomu:' + expected.novelId);
      expect(state.watchlistEpisodes).toEqual([episode(expected)]);
      expect(container.textContent).toContain(episode(expected).title);
      expect(episodeCalls().filter(([, args]) => args?.novelId === expected.novelId)).toHaveLength(1);
    },
  );

  it('refreshes all cards when leaving the tab cancels a pending Kakuyomu selection', async () => {
    const refresh = pause();
    const choice = pause();
    const updated = { ...first, lastKnownChapter: 2, newEpisodeCount: 1 };
    const currentChapters = chapters(syosetu);
    useSeriesStore.setState({
      watchlistItems: [syosetu, first],
      selectedWatchlistNovelId: 'syosetu:n1234ab',
      watchlistEpisodes: currentChapters.slice(0, 1),
    });
    invokeMock.mockImplementation(async (cmd, args) => {
      if (cmd === 'refresh_watchlist') {
        await refresh.pending;
        return [{ ...syosetu, lastKnownChapter: 2, newEpisodeCount: 1 }, updated];
      }
      if (cmd === 'get_watchlist_episodes' && args?.novelId === first.novelId) {
        await choice.pending;
        return [episode(first)];
      }
      return currentChapters;
    });

    await render('series');
    await click(messages.common.actions.refresh);
    await click(first.title);
    expect(episodeCalls()).toHaveLength(1);
    await render('translation');
    await act(async () => { refresh.resume(); });
    await render('series');
    await act(async () => { choice.resume(); });

    const state = useSeriesStore.getState();
    expect(state.selectedWatchlistNovelId).toBe('syosetu:n1234ab');
    expect(state.watchlistItems).toContainEqual(updated);
    expect(state.watchlistBadgeCount).toBe(2);
    expect(Array.from(buttonWithText(first.title)!.querySelectorAll('span'), (span) => span.textContent))
      .toContain('1');
    expect(state.watchlistEpisodes).toEqual(currentChapters);
    expect(container.textContent).toContain('Chapter 2');
  });

  it.each([
    syosetu,
    { ...syosetu, site: 'nocturne', workUrl: 'https://novel18.syosetu.com/n1234ab/' },
  ])('keeps the $site episode list in sync with the badge after a manual refresh from Kakuyomu', async (item) => {
    useSeriesStore.setState({ watchlistItems: [first, item] });
    await render('series');
    const choice = pause();
    const currentChapters = chapters(item);
    let refreshed = false;
    invokeMock.mockImplementation(async (cmd, args) => {
      if (cmd === 'refresh_watchlist') {
        refreshed = true;
        return [first, { ...item, lastKnownChapter: 2, newEpisodeCount: 1 }];
      }
      if (cmd === 'get_watchlist_episodes' && args?.novelId === item.novelId) {
        if (refreshed) return currentChapters;
        await choice.pending;
        return currentChapters.slice(0, 1);
      }
      return [episode(first)];
    });

    await click(item.title);
    await click(messages.common.actions.refresh);
    expect(useSeriesStore.getState().selectedWatchlistNovelId).toBe('kakuyomu:11');
    expect(useSeriesStore.getState().watchlistBadgeCount).toBe(1);
    await act(async () => { choice.resume(); });

    const state = useSeriesStore.getState();
    expect(state.selectedWatchlistNovelId).toBe(item.site + ':' + item.novelId);
    expect(state.watchlistEpisodes).toEqual(currentChapters);
    expect(buttonWithText('Chapter 2')?.textContent).toContain(messages.series.status.new);
    await click('Chapter 2');
    expect(parseAndTranslate).toHaveBeenCalledWith(currentChapters[1].chapterUrl);
  });

  it('keeps a pending Kakuyomu selection when a later refresh reloads the previous site', async () => {
    const previous = syosetu;
    useSeriesStore.setState({
      watchlistItems: [previous, first],
      selectedWatchlistNovelId: 'syosetu:n1234ab',
      watchlistEpisodes: [episode(previous)],
    });
    await render('series');
    const choice = pause();
    const reordered = { ...episode(first), chapterNumber: 3 };
    let refreshed = false;
    invokeMock.mockImplementation(async (cmd, args) => {
      if (cmd === 'refresh_watchlist') {
        refreshed = true;
        return [previous, { ...first, lastKnownChapter: 3 }];
      }
      if (cmd === 'get_watchlist_episodes' && args?.novelId === first.novelId) {
        if (refreshed) return [reordered];
        await choice.pending;
        return [episode(first)];
      }
      return [episode(previous)];
    });

    await click(first.title);
    await click(messages.common.actions.refresh);
    await act(async () => { choice.resume(); });

    expect(useSeriesStore.getState().selectedWatchlistNovelId).toBe('kakuyomu:11');
    expect(useSeriesStore.getState().watchlistEpisodes).toEqual([reordered]);
    expect(container.textContent).toContain('#3');
  });

  it.each(['catalog', 'episode list', 'catalog after switching sites'])(
    'keeps the new order when leaving during a manual refresh of the %s',
    async (stage) => {
      const switchSites = stage === 'catalog after switching sites';
      const neighbor = switchSites ? syosetu : other;
      if (switchSites) {
        useSeriesStore.setState({
          watchlistItems: [first, neighbor],
          selectedWatchlistNovelId: 'syosetu:n1234ab',
        });
      }
      await render('series');
      const refresh = pause();
      const reordered = { ...episode(first), chapterNumber: 3 };
      const invoke = invokeMock.getMockImplementation()!;
      let refreshed = false;
      invokeMock.mockImplementation(async (cmd, args) => {
        if (cmd === 'refresh_watchlist') {
          if (stage !== 'episode list') await refresh.pending;
          refreshed = true;
          return [{ ...first, lastKnownChapter: 3 }, neighbor];
        }
        if (cmd === 'get_watchlist_episodes' && refreshed) {
          await refresh.pending;
          return [reordered];
        }
        return invoke(cmd, args);
      });
      await click(messages.common.actions.refresh);
      if (switchSites) await click(first.title);
      await render('translation');
      await act(async () => { refresh.resume(); });
      await render('series');

      expect(useSeriesStore.getState().selectedWatchlistNovelId).toBe('kakuyomu:11');
      expect(useSeriesStore.getState().watchlistEpisodes).toEqual([reordered]);
      expect(container.textContent).toContain('#3');
      expect(episodeCalls()).toHaveLength(2);
    },
  );

  it.each(['finishes first', 'is cancelled on tab change', 'fails'])(
    'keeps the displayed work in sync when a selection during startup %s',
    async (outcome) => {
      await render('series');
      const reload = pause();
      const choice = pause();
      const reordered = { ...episode(first), chapterNumber: 3 };
      const invoke = invokeMock.getMockImplementation()!;
      invokeMock.mockImplementation(async (cmd, args) => {
        if (cmd === 'list_watchlist_items') return [first, other];
        if (cmd === 'refresh_watchlist') return [{ ...first, lastKnownChapter: 3 }, other];
        if (cmd === 'get_watchlist_episodes' && args?.novelId === first.novelId) {
          await reload.pending;
          return [reordered];
        }
        if (cmd === 'get_watchlist_episodes' && args?.novelId === other.novelId) {
          await choice.pending;
          if (outcome === 'fails') throw new Error('Could not read selected work');
        }
        return invoke(cmd, args);
      });
      let startup!: Promise<void>;
      await act(async () => {
        startup = loadWatchlistOnStartupFlow(invokeCommand, useSeriesStore.getState());
      });
      await click(other.title);
      if (outcome === 'finishes first') await act(async () => { choice.resume(); });
      if (outcome === 'is cancelled on tab change') await render('translation');
      await act(async () => { reload.resume(); await startup; });
      await act(async () => { choice.resume(); });
      if (outcome === 'is cancelled on tab change') await render('series');

      const state = useSeriesStore.getState();
      if (outcome === 'finishes first') {
        expect(state.selectedWatchlistNovelId).toBe('kakuyomu:33');
        expect(state.watchlistEpisodes).toEqual([episode(other)]);
      } else {
        expect(state.selectedWatchlistNovelId).toBe('kakuyomu:11');
        expect(state.watchlistEpisodes).toEqual([reordered]);
        expect(container.textContent).toContain('#3');
      }
      if (outcome === 'fails') {
        expect(useUIStore.getState().toast?.detail).toBe('Could not read selected work');
      }
    },
  );

  it('keeps the previous selection when the new episode read fails', async () => {
    await render('series');
    await render('translation');
    const invoke = invokeMock.getMockImplementation()!;
    invokeMock.mockImplementation((cmd, args) =>
      cmd === 'get_watchlist_episodes' ? Promise.reject(new Error('read failed')) : invoke(cmd, args));
    await click(messages.translation.addToWatchlist);
    await render('series');

    expect(useSeriesStore.getState().watchlistItems).toContainEqual(added);
    expect(useSeriesStore.getState().selectedWatchlistNovelId).toBe('kakuyomu:11');
    expect(useSeriesStore.getState().watchlistEpisodes).toEqual([episode(first)]);
  });

  it('reports a failed initial read without retrying the same work indefinitely', async () => {
    invokeMock.mockRejectedValue(new Error('Initial episode read failed'));
    await render('series');
    expect(episodeCalls()).toHaveLength(1);
    expect(useSeriesStore.getState().selectedWatchlistNovelId).toBeNull();
    expect(useUIStore.getState().toast?.detail).toBe('Initial episode read failed');
  });

  it.each(['move', 'registration'])(
    'recovers on refresh after the %s episode read fails during the initial selection',
    async (operation) => {
      const initial = pause();
      const reordered = { ...episode(first), chapterNumber: 3 };
      let reads = 0;
      invokeMock.mockImplementation(async (cmd) => {
        if (cmd === 'add_watchlist_item') throw new Error('Registration failed');
        if (cmd === 'refresh_watchlist') return [{ ...first, lastKnownChapter: 3 }, other];
        if (cmd !== 'get_watchlist_episodes') return [];
        reads += 1;
        if (reads === 1) {
          await initial.pending;
          return [episode(first)];
        }
        if (reads === 2) throw new Error('Episode read failed');
        return [reordered];
      });
      await render('series');
      if (operation === 'move') {
        await click(messages.series.edit);
        const move = messages.series.moveDownAriaLabel(first.title);
        const button = container.querySelector<HTMLButtonElement>(`button[aria-label="${move}"]`);
        expect(button).toBeTruthy();
        await act(async () => { button?.click(); });
      } else {
        await registerWork();
      }
      await act(async () => { initial.resume(); });
      expect(reads).toBe(2);
      expect(useSeriesStore.getState().selectedWatchlistNovelId).toBeNull();

      await click(messages.common.actions.refresh);

      expect(useSeriesStore.getState().selectedWatchlistNovelId).toBe('kakuyomu:11');
      expect(useSeriesStore.getState().watchlistEpisodes).toEqual([reordered]);
      expect(container.textContent).toContain('#3');
    },
  );

  it('loads the first registration in SeriesManager exactly once', async () => {
    useSeriesStore.setState({ watchlistItems: [] });
    await render('series');
    await registerWork();
    expect(episodeCalls()).toHaveLength(1);
    expect(useSeriesStore.getState().watchlistEpisodes).toEqual([episode(added)]);
  });
});
