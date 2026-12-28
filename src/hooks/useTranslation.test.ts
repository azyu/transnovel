import { act, createElement, useEffect } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { useTranslation } from './useTranslation';
import { SeriesManager } from '../components/series/SeriesManager';
import { useDebugStore } from '../stores/debugStore';
import { useSeriesStore } from '../stores/seriesStore';
import { useTranslationStore } from '../stores/translationStore';
import { useUIStore } from '../stores/uiStore';
import { useUpdateStore } from '../stores/updateStore';
import type { TranslationProgress } from '../types';
import { resumeAfterResetAll, suspendForResetAll } from '../utils/resetAllGate';
import {
  filterNewProperNounEntries,
  isUpdateInstallationActive,
  markViewedChapter,
  mergeCharacterDictionaryEntries,
  resolveCharacterDictionaryTarget,
} from './useTranslation';

const { invokeMock, listenMock, runtime } = vi.hoisted(() => ({
  runtime: { isWeb: false },
  invokeMock: vi.fn(async (command: string): Promise<unknown> => {
    if (command === 'parse_chapter') {
      return {
        site: 'syosetu',
        novel_id: 'n1234',
        chapter_number: 2,
        content_hash: 'content-hash-2',
        title: '제2화',
        subtitle: '',
        paragraphs: ['본문'],
        prev_url: null,
        next_url: null,
        novel_title: '작품',
      };
    }

    if (command === 'get_chapter_list') {
      return {
        chapters: [{ number: 2, title: '제2화', url: 'https://example.com/2' }],
      };
    }

    if (command === 'translate_paragraphs_streaming') {
      return { success: false, translated: [] };
    }

    return null;
  }),
  listenMock: vi.fn<
    (event: string, handler: (event: { payload: unknown }) => unknown) => Promise<() => void>
  >(async () => vi.fn<() => void>()),
}));

vi.mock('../platform/runtime', () => ({
  get isWeb() {
    return runtime.isWeb;
  },
}));

vi.mock('@tauri-apps/api/core', () => ({
  invoke: invokeMock,
}));

vi.mock('@tauri-apps/api/event', () => ({
  listen: listenMock,
}));

let container: HTMLDivElement;
let root: Root;
type ParseAndTranslate = (url: string) => Promise<void>;
type RetryFailedParagraphs = () => Promise<void>;

let parseAndTranslate: ParseAndTranslate | null = null;
let dictionary: Pick<ReturnType<typeof useTranslation>, 'getCharacterDictionary' | 'saveCharacterDictionary'> | null = null;
let retryFailedParagraphs: RetryFailedParagraphs | null = null;
let parseChapter: ReturnType<typeof useTranslation>['parseChapter'];
let loading = false;
let batchProgressWhenInteractive: TranslationProgress | null | 'not-observed';
let unsubscribeTranslationState: (() => void) | null = null;

function TranslationHarness() {
  const {
    parseChapter: runParseChapter,
    parseAndTranslate: runParseAndTranslate,
    retryFailedParagraphs: runRetryFailedParagraphs,
    loading: isLoading,
    getCharacterDictionary,
    saveCharacterDictionary,
  } = useTranslation();

  useEffect(() => {
    parseChapter = runParseChapter;
    parseAndTranslate = runParseAndTranslate;
    retryFailedParagraphs = runRetryFailedParagraphs;
    loading = isLoading;
    dictionary = { getCharacterDictionary, saveCharacterDictionary };
  }, [runParseChapter, runParseAndTranslate, runRetryFailedParagraphs, isLoading, getCharacterDictionary, saveCharacterDictionary]);

  return null;
}

describe('useTranslation interactive flow', () => {
  beforeEach(() => {
    container = document.createElement('div');
    document.body.appendChild(container);
    root = createRoot(container);
    batchProgressWhenInteractive = 'not-observed';
    parseAndTranslate = null;
    retryFailedParagraphs = null;

    useUpdateStore.setState({ status: 'idle' });
    useTranslationStore.setState({ isTranslating: false });
    useSeriesStore.setState({
      watchlistItems: [],
      selectedWatchlistNovelId: null,
      watchlistEpisodes: [],
      watchlistBadgeCount: 0,
      batchProgress: {
        current_chapter: 2,
        total_chapters: 2,
        chapter_title: '제2화',
        status: 'completed',
      },
    });

    unsubscribeTranslationState = useTranslationStore.subscribe((state) => {
      if (state.isTranslating && batchProgressWhenInteractive === 'not-observed') {
        batchProgressWhenInteractive = useSeriesStore.getState().batchProgress;
      }
    });
    vi.clearAllMocks();
  });

  afterEach(() => {
    unsubscribeTranslationState?.();
    unsubscribeTranslationState = null;
    act(() => {
      root.unmount();
    });
    container.remove();
    vi.clearAllMocks();
  });

  it('saves a dictionary when no reset runs', async () => {
    await act(async () => {
      root.render(createElement(TranslationHarness));
    });

    await dictionary!.saveCharacterDictionary('syosetu', 'n1234', [], '7');

    expect(invokeMock).toHaveBeenCalledWith('save_novel_character_dictionary', {
      site: 'syosetu', novelId: 'n1234', entries: [], resetRevision: '7',
    });
  });

  it('refuses a review save whose dictionary read finished after a reset started', async () => {
    const defaultInvoke = invokeMock.getMockImplementation()!;
    let finishRead!: () => void;
    invokeMock.mockImplementation(async (command: string) => {
      if (command === 'get_novel_character_dictionary') {
        await new Promise<void>((resolve) => {
          finishRead = resolve;
        });
        return { entries: [], resetRevision: null } as never;
      }
      return defaultInvoke(command);
    });
    await act(async () => {
      root.render(createElement(TranslationHarness));
    });

    // TranslationView reads the stored entries before a review save.
    const reviewSave = (async () => {
      const stored = await dictionary!.getCharacterDictionary('syosetu', 'n1234');
      await dictionary!.saveCharacterDictionary('syosetu', 'n1234', stored.entries, stored.resetRevision);
    })();
    await Promise.resolve();
    await suspendForResetAll();
    finishRead();
    await expect(reviewSave).rejects.toThrow();
    resumeAfterResetAll();
    invokeMock.mockImplementation(defaultInvoke);

    expect(invokeMock.mock.calls.map(([command]) => command)).not.toContain('save_novel_character_dictionary');
  });

  it('waits for a dictionary save that was already sent before the reset deletes data', async () => {
    const defaultInvoke = invokeMock.getMockImplementation()!;
    let finishSave!: () => void;
    invokeMock.mockImplementation(async (command: string) => {
      if (command === 'save_novel_character_dictionary') {
        await new Promise<void>((resolve) => {
          finishSave = resolve;
        });
        return 'saved' as never;
      }
      return defaultInvoke(command);
    });
    await act(async () => {
      root.render(createElement(TranslationHarness));
    });

    const save = dictionary!.saveCharacterDictionary('syosetu', 'n1234', [], null);
    let drained = false;
    const suspended = suspendForResetAll().then(() => {
      drained = true;
    });
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(drained).toBe(false);

    finishSave();
    await save;
    await suspended;
    expect(drained).toBe(true);
    resumeAfterResetAll();
    invokeMock.mockImplementation(defaultInvoke);
  });

  it('does not fetch a chapter while a reset runs', async () => {
    await act(async () => {
      root.render(createElement(TranslationHarness));
    });
    await suspendForResetAll();

    await act(async () => {
      await parseAndTranslate?.('https://example.com/2');
    });
    resumeAfterResetAll();

    expect(invokeMock.mock.calls.map(([command]) => command)).not.toContain('parse_chapter');
  });

  it('skips the chapter-list follow-up when a reset starts during the chapter fetch', async () => {
    const defaultInvoke = invokeMock.getMockImplementation()!;
    let finishParse!: () => void;
    invokeMock.mockImplementation(async (command: string) => {
      const result = await defaultInvoke(command);
      if (command === 'parse_chapter') {
        await new Promise<void>((resolve) => {
          finishParse = resolve;
        });
      }
      return result;
    });
    await act(async () => {
      root.render(createElement(TranslationHarness));
    });

    let parsing!: Promise<void>;
    await act(async () => {
      parsing = parseAndTranslate!('https://example.com/2');
      await Promise.resolve();
    });
    const suspended = suspendForResetAll();
    await act(async () => {
      finishParse();
      await parsing;
      await suspended;
    });
    resumeAfterResetAll();
    invokeMock.mockImplementation(defaultInvoke);

    expect(invokeMock.mock.calls.map(([command]) => command)).toContain('parse_chapter');
    expect(invokeMock.mock.calls.map(([command]) => command)).not.toContain('get_chapter_list');
  });

  it('clears completed batch state before interactive translation becomes active', async () => {
    await act(async () => {
      root.render(createElement(TranslationHarness));
    });

    expect(parseAndTranslate).not.toBeNull();

    await act(async () => {
      await parseAndTranslate?.('https://example.com/2');
    });

    expect(batchProgressWhenInteractive).toBeNull();
    expect(useSeriesStore.getState().batchProgress).toBeNull();
    expect(useTranslationStore.getState().isTranslating).toBe(true);
  });

  it('applies translated chunks without copying their text into debug logs', async () => {
    // Provider output can echo a credential; debug logs must not repeat it.
    const fakeKey = 'AIzaFakeFrontendKey-153';
    const handlers = new Map<string, (event: { payload: unknown }) => void>();
    listenMock.mockImplementation(async (event, handler) => {
      handlers.set(event, handler);
      return vi.fn<() => void>();
    });
    const originalAddDebugLog = useDebugStore.getState().addDebugLog;
    const addDebugLog = vi.fn();
    useDebugStore.setState({ addDebugLog });

    try {
      await act(async () => {
        root.render(createElement(TranslationHarness));
      });
      await act(async () => {
        await parseAndTranslate?.('https://example.com/2');
      });
      act(() => {
        handlers.get('translation-chunk')?.({
          payload: { paragraph_id: 'p-1', text: `번역 ${fakeKey}`, is_complete: true },
        });
      });

      expect(useTranslationStore.getState().paragraphById['p-1']?.translated).toBe(
        `번역 ${fakeKey}`,
      );
      const messages = addDebugLog.mock.calls.map(([, message]) => String(message));
      expect(messages.some((message) => message.startsWith('[p-1]'))).toBe(true);
      expect(messages.join('\n')).not.toContain(fakeKey.slice(0, 8));
    } finally {
      useDebugStore.setState({ addDebugLog: originalAddDebugLog });
    }
  });

  const candidate = { source_text: '葵', reading: 'あおい', target_name: '아오이' };
  const translated = ['번역 제목', '번역 부제', '', '아오이'];
  const runDictionaryTranslation = async (
    result: { success: boolean; translated: string[] },
    options: {
      eventSuccess?: boolean | null;
      beforeResult?: () => void;
      onSettings?: () => void;
      onDictionary?: () => void;
      onExtract?: () => void;
    } = {},
  ) => {
    await act(async () => root.render(createElement(TranslationHarness)));
    await invokeMock.withImplementation(async (command) => {
      if (command === 'parse_chapter') {
        return {
          site: 'syosetu', novel_id: 'n1234', chapter_number: 2, content_hash: 'revision',
          title: '原題', subtitle: '副題', paragraphs: ['', '葵'],
          prev_url: null, next_url: null, novel_title: '작품',
        };
      }
      if (command === 'mark_episode_viewed') return null;
      if (command === 'get_chapter_list') return { chapters: [] };
      if (command === 'translate_paragraphs_streaming') {
        if (options.eventSuccess !== null) {
          const handler = (name: string) => listenMock.mock.calls.find(([event]) => event === name)![1];
          handler('translation-chunk')({ payload: { paragraph_id: 'p-2', text: '다른 작품' } });
          await handler('translation-complete')({
            payload: { success: options.eventSuccess ?? true, total: 4, failed_count: 0 },
          });
        }
        options.beforeResult?.();
        return result;
      }
      if (command === 'get_settings') options.onSettings?.();
      if (command === 'get_novel_character_dictionary') {
        options.onDictionary?.();
        return { entries: [], resetRevision: '7' };
      }
      if (command === 'extract_character_dictionary_candidates') {
        options.onExtract?.();
        return [candidate];
      }
      return [];
    }, async () => {
      await act(async () => parseAndTranslate?.('https://example.com/2'));
    });
  };

  it.each([true, false, null])('uses only the command result for dictionary review (foreign completion=%s)', async (eventSuccess) => {
    await runDictionaryTranslation({ success: true, translated }, { eventSuccess });
    expect(invokeMock.mock.calls.filter(([command]) => command === 'extract_character_dictionary_candidates')).toHaveLength(1);
    expect(invokeMock).toHaveBeenCalledWith('extract_character_dictionary_candidates', {
      request: {
        site: 'syosetu', novelId: 'n1234', chapterNumber: 2, title: '原題', subtitle: '副題',
        originals: ['原題', '副題', '', '葵'],
        translateds: translated,
      },
    });
    expect(useTranslationStore.getState().pendingCharacterDictionaryReview).toEqual({
      site: 'syosetu', novel_id: 'n1234', chapter_number: 2, entries: [candidate], reset_revision: '7',
    });
  });

  it.each([
    { reason: 'stopped with a full cache hit', success: false, translated },
    { reason: 'partially translated', success: false, translated: ['번역 제목', '번역 부제', '', ''] },
    { reason: 'missing nonblank source', success: true, translated: ['번역 제목', '번역 부제', '', '  '] },
    { reason: 'truncated', success: true, translated: ['번역 제목'] },
    { reason: 'blank', success: true, translated: ['', ' ', '', ''] },
  ])('skips dictionary extraction for a $reason result despite a foreign success event', async (result) => {
    await runDictionaryTranslation(result);
    expect(invokeMock).not.toHaveBeenCalledWith('extract_character_dictionary_candidates', expect.anything());
    expect(useTranslationStore.getState().pendingCharacterDictionaryReview).toBeNull();
  });

  it.each(['beforeResult', 'onSettings', 'onDictionary'] as const)(
    'skips extraction when the same chapter is reopened during %s',
    async (stage) => {
      const reopen = vi.fn(() => {
        const store = useTranslationStore.getState();
        store.setChapterContent(store.getChapterContent());
      });
      await runDictionaryTranslation({ success: true, translated }, { [stage]: reopen });
      expect(reopen).toHaveBeenCalledOnce();
      if (stage === 'onSettings') {
        expect(invokeMock).not.toHaveBeenCalledWith('get_novel_character_dictionary', expect.anything());
      }
      expect(invokeMock).not.toHaveBeenCalledWith('extract_character_dictionary_candidates', expect.anything());
      expect(useTranslationStore.getState().pendingCharacterDictionaryReview).toBeNull();
    },
  );

  it('does not replace a new work’s dictionary review with a late extraction', async () => {
    const nextReview = { site: 'nocturne', novel_id: 'n1234', chapter_number: 2, entries: [], reset_revision: null };
    await runDictionaryTranslation({ success: true, translated }, {
      onExtract: () => {
        const chapter = useTranslationStore.getState().chapter!;
        useTranslationStore.setState({
          chapter: { ...chapter, site: nextReview.site },
          pendingCharacterDictionaryReview: nextReview,
        });
      },
    });
    expect(invokeMock).toHaveBeenCalledWith('extract_character_dictionary_candidates', expect.anything());
    expect(useTranslationStore.getState().pendingCharacterDictionaryReview).toBe(nextReview);
  });

  const watchedWork = {
    site: 'kakuyomu', novelId: '42', workUrl: 'https://kakuyomu.jp/works/42',
    title: 'Work', author: null, lastKnownChapter: 1, newEpisodeCount: 0,
    lastCheckedAt: null, lastCheckStatus: 'ok', lastCheckError: null,
  };
  const watchedEpisode = (id: string, number: number, isNew: boolean, isViewed = false) => ({
    episodeId: id, chapterNumber: number, chapterUrl: watchedWork.workUrl + '/episodes/' + id,
    title: 'Episode ' + id, isNew, isViewed, publishedAt: null, revisedAt: null,
  });

  it('keeps the original chapter error if the failed URL cannot identify a work', async () => {
    useSeriesStore.setState({ watchlistItems: [watchedWork] });
    invokeMock.mockRejectedValueOnce(new Error('Invalid chapter')).mockRejectedValueOnce(new Error('Unknown URL'));
    await act(async () => root.render(createElement(TranslationHarness)));
    await act(async () => parseChapter('https://example.com/invalid'));
    expect(useUIStore.getState().toast?.detail).toBe('Invalid chapter');
    expect(invokeMock.mock.calls.map(([command]) => command)).toEqual(['parse_chapter', 'parse_url']);
  });

  it.each(['translate', 'parse only'])('keeps a committed catalog when the chapter body fails (%s)', async (mode) => {
    const item = watchedWork;
    const episode = watchedEpisode('101', 1, false);
    const saved = [watchedEpisode('102', 1, true), watchedEpisode('101', 2, false)];
    useSeriesStore.setState({
      watchlistItems: [item], selectedWatchlistNovelId: 'kakuyomu:42', watchlistEpisodes: [episode],
    });
    await act(async () => root.render(createElement(TranslationHarness)));
    await invokeMock.withImplementation(async (command) => {
      if (command === 'parse_chapter') throw new Error('Body unavailable');
      if (command === 'parse_url') return { site: item.site, novel_id: item.novelId };
      if (command === 'list_watchlist_items') return [{ ...item, lastKnownChapter: 2, newEpisodeCount: 1 }];
      if (command === 'get_watchlist_episodes') return saved;
      throw new Error('Unexpected command ' + command);
    }, async () => {
      await act(async () => {
        if (mode === 'translate') await parseAndTranslate!(episode.chapterUrl);
        else await parseChapter(episode.chapterUrl);
      });
    });

    expect(useUIStore.getState().toast?.detail).toBe('Body unavailable');
    expect(useSeriesStore.getState().watchlistEpisodes).toEqual(saved);
    expect(useSeriesStore.getState().watchlistBadgeCount).toBe(1);
    const commands = invokeMock.mock.calls.map(([command]) => command);
    expect(commands).not.toContain('mark_episode_viewed');
    expect(commands).not.toContain('translate_paragraphs_streaming');
  });

  it.each(['translate', 'parse only'] as const)(
    'shows the persisted Kakuyomu catalog on return to Series (%s)',
    async (mode) => {
      const item = { ...watchedWork, lastKnownChapter: 2, newEpisodeCount: 1 };
      const previous = [watchedEpisode('101', 1, true), watchedEpisode('102', 2, false)];
      const reordered = [watchedEpisode('102', 1, false), watchedEpisode('101', 2, false, true)];
      const inserted = [
        watchedEpisode('103', 1, true), watchedEpisode('101', 2, false, true), watchedEpisode('104', 3, true),
      ];
      let saved = mode === 'translate' ? reordered : inserted;
      const card = () => ({ ...item, lastKnownChapter: saved.length, newEpisodeCount: saved.filter((row) => row.isNew).length });
      let finishList!: () => void;
      const listPending = new Promise<void>((resolve) => { finishList = resolve; });
      let finishRead!: () => void;
      const readPending = new Promise<void>((resolve) => { finishRead = resolve; });
      useSeriesStore.setState({
        watchlistLoaded: true, watchlistItems: [item], watchlistBadgeCount: 1,
        selectedWatchlistNovelId: 'kakuyomu:42', watchlistEpisodes: previous,
      });
      const defaultInvoke = invokeMock.getMockImplementation()!;
      await invokeMock.withImplementation(async (command) => {
        if (command === 'parse_chapter') return {
          site: item.site, novel_id: item.novelId, chapter_number: 2, episode_id: '101',
          content_hash: 'revision', title: 'Title', subtitle: '', paragraphs: ['Body'],
          prev_url: null, next_url: null, novel_title: item.title,
        };
        if (command === 'mark_episode_viewed') return {
          site: item.site, novelId: item.novelId, chapterNumber: 2, remainingNewEpisodeCount: card().newEpisodeCount,
        };
        if (command === 'get_chapter_list') {
          if (mode === 'parse only') throw new Error('List unavailable after a successful parse');
          await listPending;
          saved = inserted;
          return { chapters: saved.map((row) => ({ number: row.chapterNumber, title: row.title, url: row.chapterUrl })) };
        }
        if (command === 'list_watchlist_items') {
          if (mode === 'translate' && saved === inserted) await readPending;
          return [card()];
        }
        if (command === 'get_watchlist_episodes') return saved;
        return defaultInvoke(command);
      }, async () => {
        if (mode === 'translate') {
          await act(async () => root.render(createElement(SeriesManager)));
          await act(async () => { container.querySelector<HTMLButtonElement>('section button')!.click(); });
          await act(async () => root.render(null));
          await act(async () => root.render(createElement(SeriesManager)));
          const whileLoading = useSeriesStore.getState();
          await act(async () => { finishList(); });
          const translating = useTranslationStore.getState().isTranslating;
          await act(async () => { finishRead(); });
          expect(translating).toBe(true);
          expect(whileLoading.watchlistEpisodes).toEqual(reordered);
          expect(whileLoading.watchlistBadgeCount).toBe(0);
        } else {
          await act(async () => root.render(createElement(TranslationHarness)));
          await act(async () => parseChapter(previous[0].chapterUrl));
        }
        await act(async () => root.render(createElement(SeriesManager)));
      });

      const state = useSeriesStore.getState();
      expect(state.watchlistEpisodes).toEqual(inserted);
      expect(state.watchlistItems).toEqual([card()]);
      expect(state.watchlistBadgeCount).toBe(1);
      expect(Array.from(container.querySelectorAll('section button'), (button) => button.textContent))
        .toEqual(inserted.map((row) => expect.stringContaining('#' + row.chapterNumber + row.title)));
      const commands = invokeMock.mock.calls.map(([command]) => command);
      expect(commands).not.toContain('refresh_watchlist');
      expect(commands.includes('translate_paragraphs_streaming')).toBe(mode === 'translate');
    },
  );

  it('keeps a Kakuyomu episode ID across a reordered watchlist, translation and retry', async () => {
    const episodeId = '99999999999999999999';
    const work = 'https://kakuyomu.jp/works/42';
    const url = work + '/episodes/' + episodeId;
    const episodes = ['111', episodeId].map((id, index) => ({
      chapterNumber: index + 2, chapterUrl: work + '/episodes/' + id, episodeId: id,
      title: null, isNew: true, isViewed: false, publishedAt: null, revisedAt: null,
    }));
    useSeriesStore.setState({
      selectedWatchlistNovelId: 'kakuyomu:42',
      watchlistEpisodes: episodes,
    });
    invokeMock.mockResolvedValueOnce({
      site: 'kakuyomu', novel_id: '42', chapter_number: 2, episode_id: episodeId,
      content_hash: 'revision', title: 'Title', subtitle: '', paragraphs: ['Body'],
      prev_url: null, next_url: null, novel_title: 'Work',
    }).mockResolvedValueOnce({
      site: 'kakuyomu', novelId: '42', chapterNumber: 2, remainingNewEpisodeCount: 1,
    }).mockResolvedValueOnce({ chapters: [{ number: 2, title: 'Title', url }] });
    await act(async () => root.render(createElement(TranslationHarness)));
    await act(async () => parseAndTranslate?.(url));
    expect(invokeMock).toHaveBeenCalledWith('mark_episode_viewed', {
      site: 'kakuyomu', novelId: '42', chapterNumber: 2, episodeId,
    });
    expect(useSeriesStore.getState().watchlistEpisodes.map((item) => item.isViewed)).toEqual([false, true]);
    expect(invokeMock).toHaveBeenCalledWith('translate_paragraphs_streaming', {
      request: expect.objectContaining({ chapterNumber: 2, episodeId, paragraphs: ['Title', 'Body'] }),
    });
    await act(async () => {
      useTranslationStore.getState().setIsTranslating(false);
      useTranslationStore.getState().setFailedParagraphIndices([1]);
      await retryFailedParagraphs?.();
    });
    expect(invokeMock).toHaveBeenLastCalledWith('translate_paragraphs_streaming', {
      request: expect.objectContaining({ episodeId, paragraphs: ['Body'], originalIndices: [1] }),
    });
  });

  it('does not apply an old completion response to a new chapter list', async () => {
    await act(async () => root.render(createElement(TranslationHarness)));
    await act(async () => parseAndTranslate?.('https://example.com/2'));
    const complete = listenMock.mock.calls.find(([event]) => event === 'translation-complete')![1];
    const replacement = [{ number: 2, title: 'Other', url: 'https://example.com/other/2' }];
    invokeMock.mockImplementationOnce(async () => {
      useSeriesStore.getState().setChapterList(replacement);
      return [2];
    });
    await act(async () => {
      await complete({ payload: { success: true, failed_count: 0, total: 2 } });
    });
    expect(useSeriesStore.getState().chapterList).toBe(replacement);
  });

  it('clears completed batch state before an interactive retry becomes active', async () => {
    useTranslationStore.getState().setChapterContent({
      site: 'syosetu',
      novel_id: 'n1234',
      novel_title: '작품',
      chapter_number: 2,
      content_hash: 'content-hash-2',
      title: '제2화',
      subtitle: '',
      paragraphs: [{ id: 'p-1', original: '본문', isSpacer: false }],
      prev_url: null,
      next_url: null,
      source_url: 'https://example.com/2',
    });
    useTranslationStore.getState().setFailedParagraphIndices([1]);

    await act(async () => {
      root.render(createElement(TranslationHarness));
    });

    expect(retryFailedParagraphs).not.toBeNull();

    await act(async () => {
      await retryFailedParagraphs?.();
    });

    expect(batchProgressWhenInteractive).toBeNull();
    expect(useSeriesStore.getState().batchProgress).toBeNull();
    expect(useTranslationStore.getState().isTranslating).toBe(true);
  });
});

describe('next chapter prefetch', () => {
  const chapterUrl = 'https://ncode.syosetu.com/n1234/2/';
  const nextUrl = 'https://ncode.syosetu.com/n1234/3/';
  const defaultInvoke = invokeMock.getMockImplementation();
  const defaultListen = listenMock.getMockImplementation();
  type Listener = (event: { payload: unknown }) => void | Promise<void>;
  let listeners: Map<string, Listener>;
  let autoDictionaryEnabled: boolean;
  let prefetchResult: () => Promise<boolean>;
  let completeListeners: Listener[];
  let parseGate: Promise<void> | null;
  let extractionGate: Promise<unknown[]> | null;
  let completedChapters: () => Promise<number[]>;
  let listGate: Promise<void> | null;
  let listenGate: Promise<void> | null;
  let unlisteners: ReturnType<typeof vi.fn>[];

  const completedChapter = { site: 'syosetu', novelId: 'n1234', chapterNumber: 2 };

  const prefetchCalls = () =>
    invokeMock.mock.calls.filter(([command]) => command === 'prefetch_chapter_translation');

  const startChapter = async (chapterNextUrl: string | null, source: { site?: string; episode_id?: string } = {}) => {
    const invokeImplementation = async (command: string) => {
      if (command === 'parse_chapter') {
        if (parseGate) await parseGate;
        return {
          site: 'syosetu',
          novel_id: 'n1234',
          chapter_number: 2,
          content_hash: 'content-hash-2',
          title: '第2話',
          subtitle: '',
          paragraphs: ['本文'],
          prev_url: null,
          next_url: chapterNextUrl,
          novel_title: '작품',
          ...source,
        };
      }
      if (command === 'get_chapter_list') {
        if (listGate) await listGate;
        return { chapters: [] };
      }
      if (command === 'get_completed_chapters') return completedChapters();
      if (command === 'get_settings') {
        return [{
          key: 'auto_proper_noun_dictionary_enabled',
          value: autoDictionaryEnabled ? 'true' : 'false',
        }];
      }
      if (command === 'get_novel_character_dictionary') return { entries: [], resetRevision: null };
      if (command === 'extract_character_dictionary_candidates') {
        if (extractionGate) return extractionGate;
        return [{ source_text: '太郎', reading: 'たろう', target_name: '타로' }];
      }
      if (command === 'prefetch_chapter_translation') return prefetchResult();
      if (command === 'translate_paragraphs_streaming') {
        return { success: true, translated: ['제2화', '본문'] };
      }
      return null;
    };
    invokeMock.mockImplementation(invokeImplementation as typeof defaultInvoke & object);
    const listenImplementation = async (event: string, handler: Listener) => {
      listeners.set(event, handler);
      if (event === 'translation-complete') completeListeners.push(handler);
      if (event === 'translation-complete' && listenGate) await listenGate;
      const unlisten = vi.fn();
      unlisteners.push(unlisten);
      return unlisten;
    };
    listenMock.mockImplementation(listenImplementation as unknown as typeof defaultListen & object);

    await act(async () => {
      root.render(createElement(TranslationHarness));
    });
    await act(async () => {
      await parseAndTranslate?.(chapterUrl);
    });
  };

  const emit = async (event: string, payload: unknown) => {
    await act(async () => {
      await listeners.get(event)?.({ payload });
    });
  };

  const complete = (success: boolean) =>
    emit('translation-complete', {
      success,
      total: 2,
      failed_count: success ? 0 : 1,
      input_tokens: 0,
      output_tokens: 0,
    });

  const completionPayload = (success: boolean, stopped?: boolean) => ({
    success,
    stopped,
    total: 2,
    failed_count: success ? 0 : 1,
    input_tokens: 0,
    output_tokens: 0,
  });

  // Ends the first translation with one failed paragraph, then starts its retry.
  const startRetry = async () => {
    await startChapter(nextUrl);
    await emit('translation-failed-paragraphs', { failed_indices: [1], total: 2 });
    await complete(false);
    await act(async () => {
      await retryFailedParagraphs?.();
    });
    invokeMock.mockClear();
  };

  const completedListCalls = () =>
    invokeMock.mock.calls.filter(([command]) => command === 'get_completed_chapters');

  beforeEach(() => {
    container = document.createElement('div');
    document.body.appendChild(container);
    root = createRoot(container);
    parseAndTranslate = null;
    listeners = new Map();
    completeListeners = [];
    parseGate = null;
    extractionGate = null;
    completedChapters = async () => [2];
    listGate = null;
    listenGate = null;
    unlisteners = [];
    runtime.isWeb = false;
    useTranslationStore.setState({
      prefetchChoice: null,
      prefetchUnsaved: false,
      failedParagraphIndices: [],
    });
    autoDictionaryEnabled = false;
    prefetchResult = async () => true;
    useUpdateStore.setState({ status: 'idle' });
    useTranslationStore.getState().setChapterContent(null);
    useTranslationStore.setState({ isTranslating: false });
    useUIStore.setState({ toast: null });
    vi.clearAllMocks();
  });

  afterEach(() => {
    act(() => {
      root.unmount();
    });
    container.remove();
    if (defaultInvoke) invokeMock.mockImplementation(defaultInvoke);
    if (defaultListen) listenMock.mockImplementation(defaultListen);
    vi.clearAllMocks();
  });

  it('asks the backend to prefetch the next chapter once the current one is fully translated', async () => {
    await startChapter(nextUrl);
    expect(prefetchCalls()).toHaveLength(0);

    await complete(true);

    expect(prefetchCalls()).toEqual([['prefetch_chapter_translation', { url: nextUrl, after: completedChapter }]]);
  });

  it('does not mark the chapters of another work that was opened during the completed-list read', async () => {
    await startChapter(nextUrl);
    useSeriesStore.setState({
      chapterList: [{ number: 2, title: '第2話', url: chapterUrl, status: 'pending' }],
    });
    completedChapters = async () => {
      const chapter = useTranslationStore.getState().chapter!;
      useTranslationStore.setState({ chapter: { ...chapter, novelId: 'n9999' } });
      return [2];
    };

    await complete(true);

    expect(useSeriesStore.getState().chapterList[0].status).toBe('pending');
  });

  it('marks the completed chapters of the work on screen', async () => {
    await startChapter(nextUrl);
    useSeriesStore.setState({
      chapterList: [{ number: 2, title: '第2話', url: chapterUrl, status: 'pending' }],
    });

    await complete(true);

    expect(useSeriesStore.getState().chapterList[0].status).toBe('completed');
  });

  it('does not prefetch after a failed or stopped translation', async () => {
    // The reader has to retry this chapter first; translating ahead would spend tokens early.
    await startChapter(nextUrl);

    await complete(false);

    expect(prefetchCalls()).toHaveLength(0);
  });

  it('does not prefetch from the last chapter', async () => {
    await startChapter(null);

    await complete(true);

    expect(prefetchCalls()).toHaveLength(0);
  });

  it('does not prefetch while an app update is being installed', async () => {
    await startChapter(nextUrl);
    useUpdateStore.setState({ status: 'installing' });

    await complete(true);

    expect(prefetchCalls()).toHaveLength(0);
  });

  it('keeps a failed prefetch out of the error toast', async () => {
    // The chapter on screen is fine; a background failure must not interrupt reading.
    prefetchResult = async () => {
      throw new Error('provider down');
    };
    await startChapter(nextUrl);

    await complete(true);
    await act(async () => {
      await Promise.resolve();
    });

    expect(prefetchCalls()).toHaveLength(1);
    expect(useUIStore.getState().toast?.type).not.toBe('error');
  });

  it('waits for a pending dictionary review, because saving it invalidates the translation', async () => {
    autoDictionaryEnabled = true;
    await startChapter(nextUrl);
    await emit('translation-chunk', { paragraph_id: 'title', text: '제2화', is_complete: true });

    await complete(true);

    expect(useTranslationStore.getState().pendingCharacterDictionaryReview).not.toBeNull();
    expect(prefetchCalls()).toHaveLength(0);

    await act(async () => {
      useTranslationStore.getState().setPendingCharacterDictionaryReview(null);
    });

    expect(prefetchCalls()).toEqual([['prefetch_chapter_translation', { url: nextUrl, after: completedChapter }]]);
  });

  it('drops the deferred prefetch when the reader left the chapter during the review', async () => {
    autoDictionaryEnabled = true;
    await startChapter(nextUrl);
    await emit('translation-chunk', { paragraph_id: 'title', text: '제2화', is_complete: true });
    await complete(true);

    // Opening another chapter replaces the content and clears the pending review.
    await act(async () => {
      useTranslationStore.getState().setChapterContent(null);
    });

    expect(prefetchCalls()).toHaveLength(0);
  });

  it('drops the deferred prefetch when the same chapter is loaded again during the review', async () => {
    // The new load starts its own translation, which schedules its own prefetch when it
    // completes. The old one would fire early, and then the chapter would prefetch twice.
    autoDictionaryEnabled = true;
    await startChapter(nextUrl);
    await emit('translation-chunk', { paragraph_id: 'title', text: '제2화', is_complete: true });
    await complete(true);
    expect(useTranslationStore.getState().pendingCharacterDictionaryReview).not.toBeNull();

    await act(async () => {
      useTranslationStore.getState().setChapterContent({
        site: 'syosetu',
        novel_id: 'n1234',
        chapter_number: 2,
        content_hash: 'content-hash-2',
        title: '第2話',
        subtitle: '',
        paragraphs: [],
        prev_url: null,
        next_url: nextUrl,
        source_url: chapterUrl,
      });
    });

    expect(prefetchCalls()).toHaveLength(0);
  });

  it('does not prefetch when the reader left the chapter before its translation finished', async () => {
    // The next chapter of a chapter nobody is reading would be translated for nothing.
    await startChapter(nextUrl);
    await act(async () => {
      useTranslationStore.getState().setChapterContent(null);
    });

    await complete(true);

    expect(prefetchCalls()).toHaveLength(0);
  });

  it('waits for a review that an earlier chapter left pending', async () => {
    // Candidate extraction for the previous chapter can finish after this one opened.
    await startChapter(nextUrl);
    await act(async () => {
      useTranslationStore.getState().setPendingCharacterDictionaryReview({
        site: 'syosetu',
        novel_id: 'n1234',
        chapter_number: 1,
        entries: [{ source_text: '太郎', reading: 'たろう', target_name: '타로' }],
        reset_revision: null,
      });
    });

    await complete(true);

    expect(prefetchCalls()).toHaveLength(0);

    await act(async () => {
      useTranslationStore.getState().setPendingCharacterDictionaryReview(null);
    });

    expect(prefetchCalls()).toEqual([['prefetch_chapter_translation', { url: nextUrl, after: completedChapter }]]);
  });

  it('does not prefetch when another navigation started during candidate extraction', async () => {
    autoDictionaryEnabled = true;
    let finishExtraction: (entries: unknown[]) => void = () => {};
    extractionGate = new Promise((resolve) => {
      finishExtraction = resolve;
    });
    await startChapter(nextUrl);
    await emit('translation-chunk', { paragraph_id: 'title', text: '제2화', is_complete: true });
    let completion: void | Promise<void>;
    await act(async () => {
      completion = listeners.get('translation-complete')?.({ payload: completionPayload(true) });
    });

    let finishParse: () => void = () => {};
    parseGate = new Promise((resolve) => {
      finishParse = resolve;
    });
    let navigation: Promise<void> | undefined;
    await act(async () => {
      navigation = parseAndTranslate?.('https://ncode.syosetu.com/n9999/1/');
    });
    await act(async () => {
      finishExtraction([]);
      await completion;
    });

    expect(prefetchCalls()).toHaveLength(0);

    await act(async () => {
      finishParse();
      await navigation;
    });
  });

  it('translates and prefetches once when the same URL is loaded twice at once', async () => {
    await startChapter(nextUrl);
    completeListeners = [];
    await act(async () => {
      useTranslationStore.setState({ isTranslating: false });
      await Promise.all([parseAndTranslate?.(chapterUrl), parseAndTranslate?.(chapterUrl)]);
    });
    expect(completeListeners).toHaveLength(1);

    await act(async () => {
      await Promise.all(completeListeners.map((handler) => handler({ payload: completionPayload(true) })));
    });

    expect(prefetchCalls()).toHaveLength(1);
  });

  it.each([
    ['translating', () => parseAndTranslate],
    ['parse-only', () => parseChapter],
  ])('drops the deferred prefetch when a %s navigation starts during the review', async (_, navigate) => {
    autoDictionaryEnabled = true;
    await startChapter(nextUrl);
    await emit('translation-chunk', { paragraph_id: 'title', text: '제2화', is_complete: true });
    await complete(true);
    expect(useTranslationStore.getState().pendingCharacterDictionaryReview).not.toBeNull();

    let finishParse: () => void = () => {};
    parseGate = new Promise((resolve) => {
      finishParse = resolve;
    });
    let navigation: Promise<void> | undefined;
    await act(async () => {
      navigation = navigate()?.('https://ncode.syosetu.com/n9999/1/');
    });
    await act(async () => {
      useTranslationStore.getState().setPendingCharacterDictionaryReview(null);
    });

    expect(prefetchCalls()).toHaveLength(0);

    await act(async () => {
      finishParse();
      await navigation;
    });
  });

  it('does not prefetch a chapter that completes after the setting was switched off', async () => {
    // The stored value can still be "on" while the settings write is pending.
    await startChapter(nextUrl);
    await useTranslationStore.getState().choosePrefetch(false);

    await complete(true);

    expect(prefetchCalls()).toHaveLength(0);
  });

  it('does not prefetch while the selected setting is not saved', async () => {
    // The stored value is "on", and the last write of the selection "on" failed.
    await startChapter(nextUrl);
    useTranslationStore.setState({ prefetchChoice: true, prefetchUnsaved: true });

    await complete(true);

    expect(prefetchCalls()).toHaveLength(0);
  });

  it('does not prefetch when the completion event says the translation was stopped', async () => {
    await startChapter(nextUrl);

    await emit('translation-complete', completionPayload(true, true));

    expect(prefetchCalls()).toHaveLength(0);
  });

  it('refreshes the completed list and prefetches once after a retry completes the chapter', async () => {
    // A finished prefetch refreshes the list again, so report that nothing was prefetched.
    prefetchResult = async () => false;
    await startRetry();

    await complete(true);

    expect(completedListCalls()).toHaveLength(1);
    expect(prefetchCalls()).toEqual([['prefetch_chapter_translation', { url: nextUrl, after: completedChapter }]]);
  });

  it('prefetches once when two retries of one load receive the same success event', async () => {
    await startRetry();
    completeListeners = [];
    await act(async () => {
      // The translating state normally keeps a second retry from starting.
      for (let retry = 0; retry < 2; retry += 1) {
        useTranslationStore.setState({ failedParagraphIndices: [1], isTranslating: false });
        await retryFailedParagraphs?.();
      }
    });
    expect(completeListeners).toHaveLength(2);

    await act(async () => {
      await Promise.all(completeListeners.map((handler) => handler({ payload: completionPayload(true) })));
    });

    expect(prefetchCalls()).toHaveLength(1);
  });

  it('does not prefetch after a retry that still has failed paragraphs', async () => {
    await startRetry();

    await emit('translation-failed-paragraphs', { failed_indices: [1], total: 2 });
    await complete(false);

    expect(prefetchCalls()).toHaveLength(0);
  });

  it('sends a paragraph again that a retry reported as failed, and finishes the chapter then', async () => {
    // The backend reports a paragraph that it did not send, because a substitution rule
    // removed its text, in the same way.
    await startRetry();
    await emit('translation-failed-paragraphs', { failed_indices: [1], total: 2 });
    await complete(false);
    expect(useTranslationStore.getState().failedParagraphIndices).toEqual([1]);

    await act(async () => {
      await retryFailedParagraphs?.();
    });

    expect(translateCalls()).toEqual([
      [
        'translate_paragraphs_streaming',
        expect.objectContaining({ request: expect.objectContaining({ originalIndices: [1] }) }),
      ],
    ]);
    await complete(true);
    expect(prefetchCalls()).toEqual([['prefetch_chapter_translation', { url: nextUrl, after: completedChapter }]]);
  });

  it('does not prefetch after a stopped retry', async () => {
    await startRetry();

    await emit('translation-complete', completionPayload(true, true));

    expect(prefetchCalls()).toHaveLength(0);
  });

  it('does not prefetch when the reader navigated away before the retry completed', async () => {
    await startRetry();
    await act(async () => {
      await parseChapter?.('https://ncode.syosetu.com/n9999/1/');
    });
    invokeMock.mockClear();

    await complete(true);

    expect(prefetchCalls()).toHaveLength(0);
  });

  it('runs the dictionary review before the prefetch after a retry completes the chapter', async () => {
    autoDictionaryEnabled = true;
    await startRetry();
    await emit('translation-chunk', { paragraph_id: 'p-1', text: '본문', is_complete: true });
    act(() => useTranslationStore.getState().updateTitleTranslation('제2화'));

    await complete(true);

    expect(useTranslationStore.getState().pendingCharacterDictionaryReview).not.toBeNull();
    expect(prefetchCalls()).toHaveLength(0);

    await act(async () => {
      useTranslationStore.getState().setPendingCharacterDictionaryReview(null);
    });

    expect(prefetchCalls()).toEqual([['prefetch_chapter_translation', { url: nextUrl, after: completedChapter }]]);
  });

  it('refreshes the completed list after a stop that arrived while the result was saved', async () => {
    // The backend saved the complete chapter, then reported the Stop.
    await startChapter(nextUrl);
    invokeMock.mockClear();

    await emit('translation-complete', { ...completionPayload(true, true), success: false });

    expect(completedListCalls()).toHaveLength(1);
    expect(prefetchCalls()).toHaveLength(0);
  });

  it('does not prefetch after a retry that started while another chapter was loading', async () => {
    // The old chapter is still on screen when the retry starts and when it completes.
    await startChapter(nextUrl);
    await emit('translation-failed-paragraphs', { failed_indices: [1], total: 2 });
    await complete(false);
    let finishParse: () => void = () => {};
    parseGate = new Promise((resolve) => {
      finishParse = resolve;
    });
    let navigation: Promise<void> | undefined;
    await act(async () => {
      navigation = parseChapter?.('https://ncode.syosetu.com/n9999/1/');
    });
    await act(async () => {
      await retryFailedParagraphs?.();
    });

    await complete(true);

    expect(prefetchCalls()).toHaveLength(0);

    await act(async () => {
      finishParse();
      await navigation;
    });
  });

  const translateCalls = () =>
    invokeMock.mock.calls.filter(([command]) => command === 'translate_paragraphs_streaming');
  const stopCalls = () =>
    invokeMock.mock.calls.filter(([command]) => command === 'stop_translation');

  const gate = () => {
    let release: () => void = () => {};
    const promise = new Promise<void>((resolve) => {
      release = resolve;
    });
    return { promise, release };
  };

  it('does not prefetch when the backend did not store the chapter as completed', async () => {
    // A substitution rule can remove a paragraph: success, but never completed.
    completedChapters = async () => [1];
    await startChapter(nextUrl);

    await complete(true);

    expect(prefetchCalls()).toHaveLength(0);
  });

  it('does not prefetch when the completed list cannot be read', async () => {
    completedChapters = async () => {
      throw new Error('db locked');
    };
    await startChapter(nextUrl);

    await complete(true);

    expect(prefetchCalls()).toHaveLength(0);
  });

  it('does not prefetch after a retry that translated only part of the chapter', async () => {
    completedChapters = async () => [];
    await startRetry();

    await complete(true);

    expect(prefetchCalls()).toHaveLength(0);
  });

  it('does not retry the failed paragraphs of the previous chapter', async () => {
    await startChapter(nextUrl);
    await emit('translation-failed-paragraphs', { failed_indices: [1], total: 2 });
    await complete(false);
    const list = gate();
    listGate = list.promise;
    let navigation: Promise<void> | undefined;
    await act(async () => {
      navigation = parseAndTranslate?.('https://ncode.syosetu.com/n9999/1/');
    });
    invokeMock.mockClear();

    await act(async () => {
      await retryFailedParagraphs?.();
    });

    expect(translateCalls()).toHaveLength(0);

    await act(async () => {
      list.release();
      await navigation;
    });
  });

  it('keeps the chapter on screen when a retry starts while a load is parsing', async () => {
    await startChapter(nextUrl);
    await emit('translation-failed-paragraphs', { failed_indices: [1], total: 2 });
    await complete(false);
    const onScreen = useTranslationStore.getState().chapter;
    const parse = gate();
    parseGate = parse.promise;
    invokeMock.mockClear();
    let navigation: Promise<void> | undefined;
    await act(async () => {
      navigation = parseAndTranslate?.('https://ncode.syosetu.com/n9999/1/');
    });
    await act(async () => {
      await retryFailedParagraphs?.();
    });

    await act(async () => {
      parse.release();
      await navigation;
    });

    expect(useTranslationStore.getState().chapter).toBe(onScreen);
    expect(translateCalls()).toHaveLength(1);
    expect(useTranslationStore.getState().isTranslating).toBe(true);
    expect(useUIStore.getState().toast?.message).toBe('번역 진행 중');
    expect(loading).toBe(false);
  });

  it('keeps a running retry marked as translating when the pending load fails', async () => {
    await startChapter(nextUrl);
    await emit('translation-failed-paragraphs', { failed_indices: [1], total: 2 });
    await complete(false);
    let failParse: (error: Error) => void = () => {};
    parseGate = new Promise((_, reject) => {
      failParse = reject;
    });
    let navigation: Promise<void> | undefined;
    await act(async () => {
      navigation = parseAndTranslate?.('https://ncode.syosetu.com/n9999/1/');
    });
    await act(async () => {
      await retryFailedParagraphs?.();
    });

    await act(async () => {
      failParse(new Error('offline'));
      await navigation;
    });

    expect(useTranslationStore.getState().isTranslating).toBe(true);
  });

  // Starts a translation and leaves it between "translating" and the request.
  const holdBeforeSend = async (start: () => Promise<void> | undefined) => {
    const listening = gate();
    listenGate = listening.promise;
    unlisteners = [];
    invokeMock.mockClear();
    let pending: Promise<void> | undefined;
    await act(async () => {
      pending = start();
    });
    expect(useTranslationStore.getState().isTranslating).toBe(true);
    return async () => {
      await act(async () => {
        listening.release();
        await pending;
      });
    };
  };

  it('does not send a translation that was stopped before its request', async () => {
    await startChapter(nextUrl);
    await complete(false);
    const release = await holdBeforeSend(() => parseAndTranslate?.(chapterUrl));

    expect(useTranslationStore.getState().cancelUnsentTranslation()).toBe(true);
    await release();

    expect(translateCalls()).toHaveLength(0);
    expect(stopCalls()).toHaveLength(0);
    expect(prefetchCalls()).toHaveLength(0);
    expect(useTranslationStore.getState().isTranslating).toBe(false);
    expect(unlisteners).toHaveLength(6);
    unlisteners.forEach((unlisten) => expect(unlisten).toHaveBeenCalled());
    expect(useUIStore.getState().toast?.type).not.toBe('error');
  });

  it('does not send a retry that was stopped before its request, and keeps it retryable', async () => {
    await startChapter(nextUrl);
    await emit('translation-failed-paragraphs', { failed_indices: [1], total: 2 });
    await complete(false);
    const release = await holdBeforeSend(() => retryFailedParagraphs?.());

    expect(useTranslationStore.getState().cancelUnsentTranslation()).toBe(true);
    await release();

    expect(translateCalls()).toHaveLength(0);
    expect(useTranslationStore.getState().isTranslating).toBe(false);
    expect(useTranslationStore.getState().failedParagraphIndices).toEqual([1]);
    expect(unlisteners).toHaveLength(4);
    unlisteners.forEach((unlisten) => expect(unlisten).toHaveBeenCalled());
  });

  it('sends the request when nothing stopped it, and leaves a later stop to the backend', async () => {
    await startChapter(nextUrl);
    await complete(false);
    const release = await holdBeforeSend(() => parseAndTranslate?.(chapterUrl));
    await release();

    expect(translateCalls()).toHaveLength(1);
    expect(useTranslationStore.getState().cancelUnsentTranslation()).toBe(false);
  });

  it('does not send a translation when a parse-only load took over before its request', async () => {
    await startChapter(nextUrl);
    await complete(false);
    const release = await holdBeforeSend(() => parseAndTranslate?.(chapterUrl));
    await act(async () => {
      await parseChapter?.('https://ncode.syosetu.com/n9999/1/');
    });
    await release();

    expect(translateCalls()).toHaveLength(0);
    expect(useTranslationStore.getState().isTranslating).toBe(false);
  });

  it('names the Kakuyomu episode of the completed chapter in the request', async () => {
    await startChapter(nextUrl, { site: 'kakuyomu', episode_id: '99999999999999999999' });

    await complete(true);

    expect(prefetchCalls()).toEqual([['prefetch_chapter_translation', {
      url: nextUrl,
      after: { ...completedChapter, site: 'kakuyomu', episodeId: '99999999999999999999' },
    }]]);
  });

  it('prefetches after a Kakuyomu episode that moved to another number during its translation', async () => {
    completedChapters = async () => [5];
    await startChapter(nextUrl, { site: 'kakuyomu', episode_id: '777' });

    await complete(true);

    expect(prefetchCalls()).toEqual([['prefetch_chapter_translation', {
      url: nextUrl,
      after: { ...completedChapter, site: 'kakuyomu', episodeId: '777' },
    }]]);
  });

  it('does not ask for a prefetch in the browser', async () => {
    runtime.isWeb = true;
    await startChapter(nextUrl);

    await complete(true);

    expect(prefetchCalls()).toHaveLength(0);
  });
});

describe('overlapping chapter loads', () => {
  const urlOf = (chapter: number) => `https://ncode.syosetu.com/n1234/${chapter}/`;
  const defaultInvoke = invokeMock.getMockImplementation();
  const defaultListen = listenMock.getMockImplementation();
  type Listener = (event: { payload: unknown }) => void | Promise<void>;
  let listeners: Listener[];
  let parses: Map<string, { resolve: () => void; reject: () => void }>;

  const calls = (name: string) => invokeMock.mock.calls.filter(([command]) => command === name);
  const callsWithArgs = (name: string) =>
    calls(name).map((call) => (call as unknown[])[1]);

  beforeEach(async () => {
    container = document.createElement('div');
    document.body.appendChild(container);
    root = createRoot(container);
    listeners = [];
    parses = new Map();
    runtime.isWeb = false;
    const invokeImplementation = async (command: string, args?: { url: string }) => {
      if (command === 'parse_chapter') {
        const chapter = Number(args!.url.split('/').at(-2));
        return new Promise((resolve, reject) => {
          parses.set(args!.url, {
            resolve: () => resolve({
              site: 'syosetu',
              novel_id: 'n1234',
              chapter_number: chapter,
              content_hash: `hash-${chapter}`,
              title: `第${chapter}話`,
              subtitle: '',
              paragraphs: ['本文'],
              prev_url: urlOf(chapter - 1),
              next_url: urlOf(chapter + 1),
              novel_title: '작품',
            }),
            reject: () => reject(new Error('offline')),
          });
        });
      }
      if (command === 'get_chapter_list') return { chapters: [] };
      if (command === 'get_completed_chapters') return [1, 3];
      if (command === 'get_settings') {
        return [{ key: 'auto_proper_noun_dictionary_enabled', value: 'false' }];
      }
      if (command === 'prefetch_chapter_translation') return false;
      if (command === 'translate_paragraphs_streaming') {
        return { success: true, translated: ['제목', '본문'] };
      }
      return null;
    };
    invokeMock.mockImplementation(invokeImplementation as unknown as typeof defaultInvoke & object);
    listenMock.mockImplementation((async (event: string, handler: Listener) => {
      if (event === 'translation-complete') listeners.push(handler);
      return vi.fn();
    }) as unknown as typeof defaultListen & object);
    useUpdateStore.setState({ status: 'idle' });
    useTranslationStore.getState().setChapterContent(null);
    useTranslationStore.setState({ isTranslating: false, prefetchChoice: null });
    useUIStore.setState({ toast: null });
    vi.clearAllMocks();
    await act(async () => {
      root.render(createElement(TranslationHarness));
    });
  });

  afterEach(() => {
    act(() => {
      root.unmount();
    });
    container.remove();
    if (defaultInvoke) invokeMock.mockImplementation(defaultInvoke);
    if (defaultListen) listenMock.mockImplementation(defaultListen);
    vi.clearAllMocks();
  });

  const startBoth = async (
    first: ParseAndTranslate | null,
    second: ParseAndTranslate | null,
  ) => {
    const pending: Promise<void>[] = [];
    await act(async () => {
      pending.push(first!(urlOf(1)));
      pending.push(second!(urlOf(3)));
    });
    return pending;
  };

  const settle = async (chapter: number, pending: Promise<void>, outcome: 'resolve' | 'reject' = 'resolve') => {
    await act(async () => {
      parses.get(urlOf(chapter))![outcome]();
      await pending;
    });
  };

  const completeAll = async (success: boolean) => {
    await act(async () => {
      await Promise.all(listeners.map((handler) => handler({
        payload: { success, total: 2, failed_count: success ? 0 : 1, input_tokens: 0, output_tokens: 0 },
      })));
    });
  };

  it.each([[[1, 3]], [[3, 1]]])('lets the latest load win when parses finish in the order %j', async (order) => {
    const pending = await startBoth(parseAndTranslate, parseAndTranslate);
    for (const chapter of order) {
      await settle(chapter, pending[chapter === 1 ? 0 : 1]);
    }

    expect(useTranslationStore.getState().chapter?.chapterNumber).toBe(3);
    expect(calls('translate_paragraphs_streaming')).toHaveLength(1);
    expect(callsWithArgs('translate_paragraphs_streaming')[0]).toMatchObject({ request: { chapterNumber: 3 } });
    expect(calls('mark_episode_viewed')).toHaveLength(1);

    await completeAll(true);

    expect(callsWithArgs('prefetch_chapter_translation')).toEqual([{
      url: urlOf(4),
      after: { site: 'syosetu', novelId: 'n1234', chapterNumber: 3 },
    }]);
  });

  it('does not prefetch when the winning load then fails to translate', async () => {
    const pending = await startBoth(parseAndTranslate, parseAndTranslate);
    await settle(1, pending[0]);
    await settle(3, pending[1]);

    await completeAll(false);

    expect(calls('prefetch_chapter_translation')).toHaveLength(0);
  });

  it('keeps the newer load loading and stays silent when a superseded parse fails', async () => {
    const pending = await startBoth(parseAndTranslate, parseAndTranslate);

    await settle(1, pending[0], 'reject');

    expect(useUIStore.getState().toast).toBeNull();
    expect(loading).toBe(true);
    await settle(3, pending[1]);
    expect(loading).toBe(false);
  });

  it.each([['resolve'], ['reject']] as const)('ignores a superseded parse-only load whose parse will %s', async (outcome) => {
    const pending = await startBoth(parseChapter, parseChapter);

    await settle(1, pending[0], outcome);

    expect(useTranslationStore.getState().chapter).toBeNull();
    expect(useUIStore.getState().toast).toBeNull();
    expect(loading).toBe(true);
    expect(calls('mark_episode_viewed')).toHaveLength(0);
    await settle(3, pending[1]);
    expect(useTranslationStore.getState().chapter?.chapterNumber).toBe(3);
    expect(loading).toBe(false);
  });
});

describe('retryFailedParagraphs unfinished paragraphs', () => {
  type Handler = (event: { payload: unknown }) => void;
  let handlers: Map<string, Handler>;
  let retryCalls: { paragraphs: string[]; originalIndices: number[] }[];
  let settleRetry: { resolve: () => void; reject: (error: unknown) => void } | null;

  // Original index 0 is the title; chapters without a subtitle map p-N to index N.
  const setChapter = (novelId: string, prefix: string) => {
    useTranslationStore.getState().setChapterContent({
      site: 'syosetu',
      novel_id: novelId,
      novel_title: '작품',
      chapter_number: 2,
      content_hash: `hash-${novelId}`,
      title: `${prefix}제목`,
      subtitle: '',
      paragraphs: [1, 2, 3, 4].map((n) => ({ id: `p-${n}`, original: `${prefix}원문${n}`, isSpacer: false })),
      prev_url: null,
      next_url: null,
      source_url: `https://example.com/${novelId}`,
    });
  };

  const emit = (event: string, payload: unknown) => {
    act(() => {
      handlers.get(event)?.({ payload });
    });
  };

  // Returns the pending retry inside an object: an async function returning the
  // promise itself would wait for it, and it settles only when the test settles it.
  const startRetry = async () => {
    let finished!: Promise<void>;
    await act(async () => {
      finished = retryFailedParagraphs!();
      await vi.waitFor(() => expect(settleRetry).not.toBeNull());
    });
    return { finished };
  };

  const settle = async ({ finished }: { finished: Promise<void> }, outcome: 'resolve' | 'reject') => {
    await act(async () => {
      const current = settleRetry!;
      settleRetry = null;
      if (outcome === 'resolve') current.resolve();
      else current.reject('provider rejected');
      await finished;
    });
  };

  const failedState = () => {
    const { failedParagraphIndices, isTranslating } = useTranslationStore.getState();
    return { failedParagraphIndices, isTranslating };
  };

  beforeEach(async () => {
    container = document.createElement('div');
    document.body.appendChild(container);
    root = createRoot(container);
    handlers = new Map();
    retryCalls = [];
    settleRetry = null;
    vi.clearAllMocks();
    useUpdateStore.setState({ status: 'idle' });
    useTranslationStore.setState({ isTranslating: false, translatedTitle: undefined, translatedSubtitle: undefined });
    listenMock.mockImplementation(async (event, handler) => {
      handlers.set(event, handler);
      return () => {
        if (handlers.get(event) === handler) handlers.delete(event);
      };
    });
    invokeMock.mockImplementation(async (command: string, args?: unknown) => {
      if (command !== 'translate_paragraphs_streaming') return null;
      const { request } = args as { request: { paragraphs: string[]; originalIndices: number[] } };
      retryCalls.push({ paragraphs: request.paragraphs, originalIndices: request.originalIndices });
      return new Promise<null>((resolve, reject) => {
        settleRetry = { resolve: () => resolve(null), reject };
      });
    });
    setChapter('n-a', 'A');
    useTranslationStore.getState().setFailedParagraphIndices([0, 2, 4]);
    await act(async () => {
      root.render(createElement(TranslationHarness));
    });
  });

  afterEach(() => {
    act(() => {
      root.unmount();
    });
    container.remove();
    listenMock.mockImplementation(async () => vi.fn<() => void>());
    vi.clearAllMocks();
  });

  it('keeps the failed paragraphs listed while the retry runs and hides the retry action', async () => {
    const finished = await startRetry();

    expect(retryCalls).toEqual([
      { paragraphs: ['A제목', 'A원문2', 'A원문4'], originalIndices: [0, 2, 4] },
    ]);
    expect(failedState()).toEqual({ failedParagraphIndices: [0, 2, 4], isTranslating: true });

    await settle(finished, 'reject');
  });

  it('does not submit a retry cancelled during listener registration', async () => {
    const unsubscribe = vi.fn<() => void>();
    listenMock.mockImplementationOnce(async () => {
      useTranslationStore.getState().cancelUnsentTranslation();
      return unsubscribe;
    });
    invokeMock.mockImplementation(async () => null);

    await act(async () => {
      await retryFailedParagraphs!();
    });

    expect(invokeMock).not.toHaveBeenCalledWith('translate_paragraphs_streaming', expect.anything());
    expect(unsubscribe).toHaveBeenCalledOnce();
    expect(handlers.size).toBe(0);
    expect(failedState()).toEqual({ failedParagraphIndices: [0, 2, 4], isTranslating: false });
  });

  it('releases partial listeners and the retry lock if registration fails', async () => {
    const unsubscribe = vi.fn<() => void>();
    listenMock.mockResolvedValueOnce(unsubscribe).mockRejectedValueOnce(new Error('listen rejected'));

    await act(async () => {
      await retryFailedParagraphs!();
    });

    expect(unsubscribe).toHaveBeenCalledOnce();
    expect(retryCalls).toEqual([]);
    expect(failedState()).toEqual({ failedParagraphIndices: [0, 2, 4], isTranslating: false });
  });

  it('keeps the paragraphs retryable when another window holds the translation job', async () => {
    // The backend refuses the command (HTTP 409 in the browser) before it emits an event.
    const conflict = '다른 창에서 번역 중입니다.';
    const accept = invokeMock.getMockImplementation()!;
    invokeMock.mockImplementation(async (command: string) => {
      if (command === 'translate_paragraphs_streaming') throw new Error(conflict);
      return null;
    });
    await act(async () => {
      await retryFailedParagraphs!();
    });
    expect(failedState()).toEqual({ failedParagraphIndices: [0, 2, 4], isTranslating: false });

    invokeMock.mockImplementation(accept);
    const next = await startRetry();
    expect(retryCalls).toEqual([
      { paragraphs: ['A제목', 'A원문2', 'A원문4'], originalIndices: [0, 2, 4] },
    ]);
    await settle(next, 'reject');
  });

  it('does not count a preview as delivered or overwrite an unrelated paragraph', async () => {
    const finished = await startRetry();
    emit('translation-chunk', { paragraph_id: 'p-2', text: 'preview', is_complete: false });
    emit('translation-chunk', { paragraph_id: 'p-3', text: 'unrelated', is_complete: true });
    await settle(finished, 'reject');
    expect(failedState()).toEqual({ failedParagraphIndices: [0, 2, 4], isTranslating: false });
    const { paragraphById } = useTranslationStore.getState();
    expect(paragraphById['p-2']?.translated).toBeUndefined();
    expect(paragraphById['p-3']?.translated).toBeUndefined();
  });

  it('does not stop a new chapter when an earlier retry is rejected', async () => {
    const finished = await startRetry();
    setChapter('n-b', 'B');
    useTranslationStore.getState().setIsTranslating(true);
    await settle(finished, 'reject');
    expect(failedState()).toEqual({ failedParagraphIndices: [], isTranslating: true });
  });

  it('restores every submitted paragraph when the command is rejected', async () => {
    const finished = await startRetry();
    await settle(finished, 'reject');

    expect(failedState()).toEqual({ failedParagraphIndices: [0, 2, 4], isTranslating: false });

    const next = await startRetry();
    expect(retryCalls[1]).toEqual({ paragraphs: ['A제목', 'A원문2', 'A원문4'], originalIndices: [0, 2, 4] });
    await settle(next, 'reject');
  });

  it('keeps only paragraphs without a translation when the command is rejected after partial success', async () => {
    const finished = await startRetry();
    emit('translation-chunk', { paragraph_id: 'title', text: 'A번역제목', is_complete: true });
    await settle(finished, 'reject');

    expect(failedState()).toEqual({ failedParagraphIndices: [2, 4], isTranslating: false });
    expect(useTranslationStore.getState().translatedTitle).toBe('A번역제목');
  });

  it('restores every submitted paragraph when the retry is stopped before progress', async () => {
    const finished = await startRetry();
    emit('translation-complete', { success: false, total: 3, failed_count: 0, stopped: true });
    await settle(finished, 'resolve');

    expect(failedState()).toEqual({ failedParagraphIndices: [0, 2, 4], isTranslating: false });

    const next = await startRetry();
    expect(retryCalls[1]).toEqual({ paragraphs: ['A제목', 'A원문2', 'A원문4'], originalIndices: [0, 2, 4] });
    await settle(next, 'reject');
  });

  it('retries only unfinished paragraphs after a stop that follows partial success', async () => {
    const finished = await startRetry();
    emit('translation-chunk', { paragraph_id: 'p-2', text: 'A번역2', is_complete: true });
    emit('translation-chunk', { paragraph_id: 'p-4', text: '', is_complete: true });
    emit('translation-complete', { success: false, total: 3, failed_count: 0, stopped: true });
    await settle(finished, 'resolve');

    expect(failedState()).toEqual({ failedParagraphIndices: [0, 4], isTranslating: false });
    expect(useTranslationStore.getState().paragraphById['p-2']?.translated).toBe('A번역2');

    const next = await startRetry();
    expect(retryCalls[1]).toEqual({ paragraphs: ['A제목', 'A원문4'], originalIndices: [0, 4] });
    await settle(next, 'reject');
  });

  it('keeps paragraphs without a translation when the retry completes with failures', async () => {
    const finished = await startRetry();
    emit('translation-chunk', { paragraph_id: 'title', text: 'A번역제목', is_complete: true });
    emit('translation-chunk', { paragraph_id: 'p-2', text: 'A번역2', is_complete: true });
    emit('translation-failed-paragraphs', { failed_indices: [4], total: 3 });
    emit('translation-complete', { success: false, total: 3, failed_count: 1 });
    await settle(finished, 'resolve');

    expect(failedState()).toEqual({ failedParagraphIndices: [4], isTranslating: false });

    const next = await startRetry();
    expect(retryCalls[1]).toEqual({ paragraphs: ['A원문4'], originalIndices: [4] });
    await settle(next, 'reject');
  });

  it('does not retry delivered paragraphs again after a terminal chunk failure', async () => {
    // The backend reports a whole failed provider chunk, including paragraphs it already streamed and cached.
    const finished = await startRetry();
    emit('translation-chunk', { paragraph_id: 'title', text: 'A번역제목', is_complete: true });
    emit('translation-chunk', { paragraph_id: 'p-2', text: 'A번역2', is_complete: true });
    emit('translation-failed-paragraphs', { failed_indices: [0, 2, 4], total: 3 });
    emit('translation-complete', { success: false, total: 3, failed_count: 3 });
    await settle(finished, 'resolve');

    expect(failedState()).toEqual({ failedParagraphIndices: [4], isTranslating: false });

    const next = await startRetry();
    expect(retryCalls[1]).toEqual({ paragraphs: ['A원문4'], originalIndices: [4] });
    await settle(next, 'reject');
  });

  it('resubmits exactly the undelivered paragraphs when final persistence rejects the command', async () => {
    const finished = await startRetry();
    emit('translation-chunk', { paragraph_id: 'title', text: 'A번역제목', is_complete: true });
    emit('translation-chunk', { paragraph_id: 'p-4', text: 'A번역4', is_complete: true });
    emit('translation-failed-paragraphs', { failed_indices: [2], total: 3 });
    await settle(finished, 'reject');

    expect(failedState()).toEqual({ failedParagraphIndices: [2], isTranslating: false });

    const next = await startRetry();
    expect(retryCalls[1]).toEqual({ paragraphs: ['A원문2'], originalIndices: [2] });
    await settle(next, 'reject');
  });

  it('maps subtitle chapters when a stop follows usable progress', async () => {
    // With a subtitle, index 1 is the subtitle and p-N maps to index N + 1.
    useTranslationStore.getState().setChapterContent({
      site: 'syosetu',
      novel_id: 'n-s',
      novel_title: '작품',
      chapter_number: 2,
      content_hash: 'hash-n-s',
      title: 'S제목',
      subtitle: 'S부제',
      paragraphs: [1, 2, 3, 4].map((n) => ({ id: `p-${n}`, original: `S원문${n}`, isSpacer: false })),
      prev_url: null,
      next_url: null,
      source_url: 'https://example.com/n-s',
    });
    useTranslationStore.getState().setFailedParagraphIndices([1, 3, 5]);

    const finished = await startRetry();
    expect(retryCalls[0]).toEqual({ paragraphs: ['S부제', 'S원문2', 'S원문4'], originalIndices: [1, 3, 5] });
    emit('translation-chunk', { paragraph_id: 'subtitle', text: 'S번역부제', is_complete: true });
    emit('translation-chunk', { paragraph_id: 'p-4', text: 'S번역4', is_complete: true });
    emit('translation-complete', { success: false, total: 3, failed_count: 0, stopped: true });
    await settle(finished, 'resolve');

    expect(failedState()).toEqual({ failedParagraphIndices: [3], isTranslating: false });
    expect(useTranslationStore.getState().translatedSubtitle).toBe('S번역부제');
    expect(useTranslationStore.getState().paragraphById['p-4']?.translated).toBe('S번역4');

    const next = await startRetry();
    expect(retryCalls[1]).toEqual({ paragraphs: ['S원문2'], originalIndices: [3] });
    await settle(next, 'reject');
  });

  it('reports the remaining count, not the whole failed provider chunk, after partial success', async () => {
    useUIStore.setState({ toast: null });
    const finished = await startRetry();
    emit('translation-chunk', { paragraph_id: 'title', text: 'A번역제목', is_complete: true });
    emit('translation-chunk', { paragraph_id: 'p-2', text: 'A번역2', is_complete: true });
    emit('translation-failed-paragraphs', { failed_indices: [0, 2, 4], total: 3 });
    emit('translation-complete', { success: false, total: 3, failed_count: 3, input_tokens: 0, output_tokens: 0 });
    await settle(finished, 'resolve');

    expect(failedState()).toEqual({ failedParagraphIndices: [4], isTranslating: false });
    expect(useUIStore.getState().toast).toEqual({
      type: 'error',
      message: '일부 번역 실패',
      detail: '1개 항목이 여전히 실패했습니다.',
    });
  });

  it('keeps an undelivered final paragraph for the next retry when the command rejects', async () => {
    const finished = await startRetry();
    emit('translation-chunk', { paragraph_id: 'title', text: 'A번역제목', is_complete: true });
    emit('translation-chunk', { paragraph_id: 'p-2', text: 'A번역2', is_complete: true });
    await settle(finished, 'reject');

    expect(failedState()).toEqual({ failedParagraphIndices: [4], isTranslating: false });
    const next = await startRetry();
    expect(retryCalls[1]).toEqual({ paragraphs: ['A원문4'], originalIndices: [4] });
    await settle(next, 'reject');
  });

  it('retries exactly the held paragraph when only its same-source sibling was delivered', async () => {
    useTranslationStore.getState().setFailedParagraphIndices([2, 4]);
    const finished = await startRetry();
    expect(retryCalls[0]).toEqual({ paragraphs: ['A원문2', 'A원문4'], originalIndices: [2, 4] });
    emit('translation-chunk', { paragraph_id: 'p-4', text: 'B', is_complete: true });
    await settle(finished, 'reject');

    expect(failedState()).toEqual({ failedParagraphIndices: [2], isTranslating: false });
    const next = await startRetry();
    expect(retryCalls[1]).toEqual({ paragraphs: ['A원문2'], originalIndices: [2] });
    await settle(next, 'reject');
  });

  it('does not count whitespace-only text as a delivered translation', async () => {
    const finished = await startRetry();
    emit('translation-chunk', { paragraph_id: 'p-2', text: ' \n ', is_complete: true });
    emit('translation-complete', { success: false, total: 3, failed_count: 0, stopped: true });
    await settle(finished, 'resolve');

    expect(failedState()).toEqual({ failedParagraphIndices: [0, 2, 4], isTranslating: false });
  });

  it('clears the list when every submitted paragraph succeeds', async () => {
    const finished = await startRetry();
    emit('translation-chunk', { paragraph_id: 'title', text: 'A번역제목', is_complete: true });
    emit('translation-chunk', { paragraph_id: 'p-2', text: 'A번역2', is_complete: true });
    emit('translation-chunk', { paragraph_id: 'p-4', text: 'A번역4', is_complete: true });
    emit('translation-complete', { success: true, total: 3, failed_count: 0 });
    await settle(finished, 'resolve');

    expect(failedState()).toEqual({ failedParagraphIndices: [], isTranslating: false });
  });

  it('clears a title that the backend finished without a translation', async () => {
    // A substitution rule can leave no text of a title. The backend then sends no chunk for it.
    const finished = await startRetry();
    emit('translation-chunk', { paragraph_id: 'p-2', text: 'A번역2', is_complete: true });
    emit('translation-chunk', { paragraph_id: 'p-4', text: 'A번역4', is_complete: true });
    emit('translation-complete', { success: true, total: 3, failed_count: 0, stopped: false });
    await settle(finished, 'resolve');

    expect(failedState()).toEqual({ failedParagraphIndices: [], isTranslating: false });
  });

  it('keeps only the paragraphs that the backend reports when a title needs no translation', async () => {
    const finished = await startRetry();
    emit('translation-chunk', { paragraph_id: 'p-4', text: 'A번역4', is_complete: true });
    emit('translation-failed-paragraphs', { failed_indices: [2], total: 3 });
    emit('translation-complete', { success: false, total: 3, failed_count: 1, stopped: false });
    await settle(finished, 'resolve');

    expect(failedState()).toEqual({ failedParagraphIndices: [2], isTranslating: false });
  });

  it('submits only indices that map to chapter text, so the command receives aligned lists', async () => {
    useTranslationStore.getState().setFailedParagraphIndices([2, 9]);

    const finished = await startRetry();
    expect(retryCalls).toEqual([{ paragraphs: ['A원문2'], originalIndices: [2] }]);
    await settle(finished, 'reject');

    expect(failedState()).toEqual({ failedParagraphIndices: [2], isTranslating: false });
  });

  it('does not carry failures of a stopped retry into a chapter opened before its late events', async () => {
    const finished = await startRetry();
    setChapter('n-b', 'B');
    emit('translation-chunk', { paragraph_id: 'p-2', text: 'A번역2', is_complete: true });
    emit('translation-failed-paragraphs', { failed_indices: [4], total: 3 });
    emit('translation-complete', { success: false, total: 3, failed_count: 1 });
    await settle(finished, 'resolve');

    expect(useTranslationStore.getState().chapter?.novelId).toBe('n-b');
    expect(failedState()).toEqual({ failedParagraphIndices: [], isTranslating: false });
    expect(useTranslationStore.getState().paragraphById['p-2']?.translated).toBeUndefined();
  });

  it('does not restore failures of a rejected retry into a chapter opened before the rejection', async () => {
    const finished = await startRetry();
    setChapter('n-b', 'B');
    await settle(finished, 'reject');

    expect(failedState()).toEqual({ failedParagraphIndices: [], isTranslating: false });
  });
});

describe('filterNewProperNounEntries', () => {
  it('filters out entries that already exist in the saved dictionary', () => {
    const result = filterNewProperNounEntries(
      [
        {
          source_text: '鳳黎院学園',
          reading: 'ほうれいいん',
          target_name: '호레이인 학원',
          note: '학교',
        },
      ],
      [
        {
          source_text: '鳳黎院学園',
          reading: 'ほうれいいん',
          target_name: '호레이인 학원',
          note: '학교',
        },
        {
          source_text: '生徒会',
          reading: undefined,
          target_name: '학생회',
          note: '조직',
        },
      ],
    );

    expect(result).toEqual([]);
  });

  it('deduplicates repeated candidates from the same chapter', () => {
    const result = filterNewProperNounEntries(
      [],
      [
        {
          source_text: '鳳黎院学園',
          reading: 'ほうれいいん',
          target_name: '호레이인 학원',
          note: '학교',
        },
        {
          source_text: '鳳黎院学園',
          reading: 'ほうれいいん',
          target_name: '호레이인 학원',
          note: '반복',
        },
      ],
    );

    expect(result).toHaveLength(1);
    expect(result[0].source_text).toBe('鳳黎院学園');
  });

  it('ignores entries without reading information', () => {
    const result = filterNewProperNounEntries(
      [],
      [
        {
          source_text: '鳳黎院学園',
          reading: 'ほうれいいん',
          target_name: '호레이인 학원',
          note: '학교',
        },
        {
          source_text: '剣術',
          reading: undefined,
          target_name: '검술',
          note: '일반 명사',
        },
      ],
    );

    expect(result).toEqual([
      {
        source_text: '鳳黎院学園',
        reading: 'ほうれいいん',
        target_name: '호레이인 학원',
        note: '학교',
      },
    ]);
  });
});

describe('mergeCharacterDictionaryEntries', () => {
  it('preserves existing dictionary entries when adding review candidates', () => {
    const result = mergeCharacterDictionaryEntries(
      [
        {
          source_text: '周',
          reading: 'あまね',
          target_name: '아마네',
          note: '주인공',
        },
      ],
      [
        {
          source_text: '鳳黎院学園',
          reading: 'ほうれいいん',
          target_name: '호레이인 학원',
          note: '학교',
        },
      ],
    );

    expect(result).toEqual([
      {
        source_text: '周',
        reading: 'あまね',
        target_name: '아마네',
        note: '주인공',
      },
      {
        source_text: '鳳黎院学園',
        reading: 'ほうれいいん',
        target_name: '호레이인 학원',
        note: '학교',
      },
    ]);
  });

  it('prefers reviewed candidates when they replace an existing key', () => {
    const result = mergeCharacterDictionaryEntries(
      [
        {
          source_text: '周',
          reading: 'あまね',
          target_name: '기존 이름',
          note: '이전 메모',
        },
      ],
      [
        {
          source_text: '周',
          reading: 'あまね',
          target_name: '아마네',
          note: '주인공',
        },
      ],
    );

    expect(result).toEqual([
      {
        source_text: '周',
        reading: 'あまね',
        target_name: '아마네',
        note: '주인공',
      },
    ]);
  });
});

describe('resolveCharacterDictionaryTarget', () => {
  it('uses the pending review target instead of the current chapter in review mode', () => {
    expect(
      resolveCharacterDictionaryTarget(
        'review',
        { site: 'kakuyomu', novelId: 'current-work' },
        { site: 'syosetu', novel_id: 'review-work', chapter_number: 3, entries: [], reset_revision: null },
      ),
    ).toEqual({
      site: 'syosetu',
      novelId: 'review-work',
    });
  });

  it('uses the current chapter in manual mode', () => {
    expect(
      resolveCharacterDictionaryTarget(
        'manual',
        { site: 'kakuyomu', novelId: 'current-work' },
        { site: 'syosetu', novel_id: 'review-work', chapter_number: 3, entries: [], reset_revision: null },
      ),
    ).toEqual({
      site: 'kakuyomu',
      novelId: 'current-work',
    });
  });
});

describe('markViewedChapter', () => {
  it('returns the backend view update only when chapter number is present', async () => {
    const invokeMock = vi.fn(async () => ({
      site: 'kakuyomu',
      novelId: 'review-work',
      chapterNumber: 3,
      remainingNewEpisodeCount: 1,
    }));

    const update = await markViewedChapter(invokeMock as never, 'kakuyomu', 'review-work', 3, '99999999999999999999');
    const missingId = await markViewedChapter(invokeMock as never, 'kakuyomu', 'review-work', 3);
    expect(missingId).toBeNull();
    const skipped = await markViewedChapter(invokeMock as never, 'kakuyomu', 'review-work', 0);

    expect(invokeMock).toHaveBeenCalledTimes(1);
    expect(invokeMock).toHaveBeenCalledWith('mark_episode_viewed', {
      site: 'kakuyomu',
      novelId: 'review-work',
      chapterNumber: 3,
      episodeId: '99999999999999999999',
    });
    expect(update).toEqual({
      site: 'kakuyomu',
      novelId: 'review-work',
      chapterNumber: 3,
      remainingNewEpisodeCount: 1,
    });
    expect(skipped).toBeNull();
  });
});

describe('isUpdateInstallationActive', () => {
  it('blocks translation only while an update is being downloaded or installed', () => {
    expect(isUpdateInstallationActive('available')).toBe(false);
    expect(isUpdateInstallationActive('downloading')).toBe(true);
    expect(isUpdateInstallationActive('installing')).toBe(true);
    expect(isUpdateInstallationActive('error')).toBe(false);
  });
});
