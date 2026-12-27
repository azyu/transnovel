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

const { invokeMock, listenMock } = vi.hoisted(() => ({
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

vi.mock('@tauri-apps/api/core', () => ({
  invoke: invokeMock,
}));

vi.mock('@tauri-apps/api/event', () => ({
  listen: listenMock,
}));

let container: HTMLDivElement;
let root: Root;
type ParseAndTranslate = (url: string) => Promise<void>;
type RetryFailedParagraphs = (signal?: AbortSignal) => Promise<void>;

let parseChapter: ReturnType<typeof useTranslation>['parseChapter'];
let parseAndTranslate: ParseAndTranslate | null = null;
let dictionary: Pick<ReturnType<typeof useTranslation>, 'getCharacterDictionary' | 'saveCharacterDictionary'> | null = null;
let retryFailedParagraphs: RetryFailedParagraphs | null = null;
let batchProgressWhenInteractive: TranslationProgress | null | 'not-observed';
let unsubscribeTranslationState: (() => void) | null = null;

function TranslationHarness() {
  const {
    parseChapter: runParseChapter,
    parseAndTranslate: runParseAndTranslate,
    retryFailedParagraphs: runRetryFailedParagraphs,
    getCharacterDictionary,
    saveCharacterDictionary,
  } = useTranslation();

  useEffect(() => {
    parseChapter = runParseChapter;
    parseAndTranslate = runParseAndTranslate;
    retryFailedParagraphs = runRetryFailedParagraphs;
    dictionary = { getCharacterDictionary, saveCharacterDictionary };
  }, [runParseChapter, runParseAndTranslate, runRetryFailedParagraphs, getCharacterDictionary, saveCharacterDictionary]);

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

    await dictionary!.saveCharacterDictionary('syosetu', 'n1234', []);

    expect(invokeMock.mock.calls.map(([command]) => command)).toContain('save_novel_character_dictionary');
  });

  it('refuses a review save whose dictionary read finished after a reset started', async () => {
    const defaultInvoke = invokeMock.getMockImplementation()!;
    let finishRead!: () => void;
    invokeMock.mockImplementation(async (command: string) => {
      if (command === 'get_novel_character_dictionary') {
        await new Promise<void>((resolve) => {
          finishRead = resolve;
        });
        return [] as never;
      }
      return defaultInvoke(command);
    });
    await act(async () => {
      root.render(createElement(TranslationHarness));
    });

    // TranslationView reads the stored entries before a review save.
    const reviewSave = (async () => {
      const stored = await dictionary!.getCharacterDictionary('syosetu', 'n1234');
      await dictionary!.saveCharacterDictionary('syosetu', 'n1234', stored);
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
        return { cleared_cache: true } as never;
      }
      return defaultInvoke(command);
    });
    await act(async () => {
      root.render(createElement(TranslationHarness));
    });

    const save = dictionary!.saveCharacterDictionary('syosetu', 'n1234', []);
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
      if (command === 'get_novel_character_dictionary') options.onDictionary?.();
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
      site: 'syosetu', novel_id: 'n1234', chapter_number: 2, entries: [candidate],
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
    const nextReview = { site: 'nocturne', novel_id: 'n1234', chapter_number: 2, entries: [] };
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
    }, undefined);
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
    const controller = new AbortController();
    const unsubscribe = vi.fn<() => void>();
    listenMock.mockImplementationOnce(async () => {
      controller.abort();
      return unsubscribe;
    });
    invokeMock.mockImplementation(async () => null);

    await act(async () => {
      await retryFailedParagraphs!(controller.signal);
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
        { site: 'syosetu', novel_id: 'review-work', chapter_number: 3, entries: [] },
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
        { site: 'syosetu', novel_id: 'review-work', chapter_number: 3, entries: [] },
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
