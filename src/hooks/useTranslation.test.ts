import { act, createElement, useEffect } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { useTranslation } from './useTranslation';
import { useSeriesStore } from '../stores/seriesStore';
import { useTranslationStore } from '../stores/translationStore';
import { useUpdateStore } from '../stores/updateStore';
import { useUIStore } from '../stores/uiStore';
import type { TranslationProgress } from '../types';
import {
  applyTranslationChunkToReviewContent,
  buildCharacterDictionaryReviewTexts,
  createCharacterDictionaryReviewContent,
  filterNewProperNounEntries,
  isUpdateInstallationActive,
  markViewedChapter,
  mergeCharacterDictionaryEntries,
  resolveCharacterDictionaryTarget,
} from './useTranslation';

const { invokeMock, listenMock } = vi.hoisted(() => ({
  invokeMock: vi.fn(async (command: string) => {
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

    return null;
  }),
  listenMock: vi.fn(async () => vi.fn()),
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
let retryFailedParagraphs: RetryFailedParagraphs | null = null;
let parseChapter: ParseAndTranslate | null = null;
let batchProgressWhenInteractive: TranslationProgress | null | 'not-observed';
let unsubscribeTranslationState: (() => void) | null = null;

function TranslationHarness() {
  const {
    parseAndTranslate: runParseAndTranslate,
    retryFailedParagraphs: runRetryFailedParagraphs,
    parseChapter: runParseChapter,
  } = useTranslation();

  useEffect(() => {
    parseAndTranslate = runParseAndTranslate;
    retryFailedParagraphs = runRetryFailedParagraphs;
    parseChapter = runParseChapter;
  }, [runParseAndTranslate, runRetryFailedParagraphs, runParseChapter]);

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

  const prefetchCalls = () =>
    invokeMock.mock.calls.filter(([command]) => command === 'prefetch_chapter_translation');

  const startChapter = async (chapterNextUrl: string | null) => {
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
        };
      }
      if (command === 'get_chapter_list') return { chapters: [] };
      if (command === 'get_completed_chapters') return [];
      if (command === 'get_settings') {
        return [{
          key: 'auto_proper_noun_dictionary_enabled',
          value: autoDictionaryEnabled ? 'true' : 'false',
        }];
      }
      if (command === 'get_novel_character_dictionary') return [];
      if (command === 'extract_character_dictionary_candidates') {
        if (extractionGate) return extractionGate;
        return [{ source_text: '太郎', reading: 'たろう', target_name: '타로' }];
      }
      if (command === 'prefetch_chapter_translation') return prefetchResult();
      return null;
    };
    invokeMock.mockImplementation(invokeImplementation as typeof defaultInvoke & object);
    const listenImplementation = async (event: string, handler: Listener) => {
      listeners.set(event, handler);
      if (event === 'translation-complete') completeListeners.push(handler);
      return vi.fn();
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
    useTranslationStore.setState({ prefetchSwitchedOff: false, failedParagraphIndices: [] });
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

    expect(prefetchCalls()).toEqual([['prefetch_chapter_translation', { url: nextUrl }]]);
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

    expect(prefetchCalls()).toEqual([['prefetch_chapter_translation', { url: nextUrl }]]);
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
      });
    });

    await complete(true);

    expect(prefetchCalls()).toHaveLength(0);

    await act(async () => {
      useTranslationStore.getState().setPendingCharacterDictionaryReview(null);
    });

    expect(prefetchCalls()).toEqual([['prefetch_chapter_translation', { url: nextUrl }]]);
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

  it('prefetches once when two loads of the same URL receive the same success event', async () => {
    await startChapter(nextUrl);
    completeListeners = [];
    await act(async () => {
      useTranslationStore.setState({ isTranslating: false });
      await Promise.all([parseAndTranslate?.(chapterUrl), parseAndTranslate?.(chapterUrl)]);
    });
    expect(completeListeners).toHaveLength(2);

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
    useTranslationStore.getState().setPrefetchSwitchedOff(true);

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
    expect(prefetchCalls()).toEqual([['prefetch_chapter_translation', { url: nextUrl }]]);
  });

  it('prefetches once when two retries of one load receive the same success event', async () => {
    await startRetry();
    completeListeners = [];
    await act(async () => {
      useTranslationStore.getState().setFailedParagraphIndices([1]);
      await retryFailedParagraphs?.();
      useTranslationStore.getState().setFailedParagraphIndices([1]);
      await retryFailedParagraphs?.();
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

    await complete(true);

    expect(useTranslationStore.getState().pendingCharacterDictionaryReview).not.toBeNull();
    expect(prefetchCalls()).toHaveLength(0);

    await act(async () => {
      useTranslationStore.getState().setPendingCharacterDictionaryReview(null);
    });

    expect(prefetchCalls()).toEqual([['prefetch_chapter_translation', { url: nextUrl }]]);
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

describe('createCharacterDictionaryReviewContent', () => {
  it('captures translated chunks against the completed chapter snapshot', () => {
    const reviewContent = createCharacterDictionaryReviewContent({
      site: 'syosetu',
      novel_id: 'n1234',
      chapter_number: 7,
      content_hash: 'test-content-hash',
      title: '原題',
      subtitle: '副題',
      paragraphs: ['一段落', '二段落'],
      prev_url: null,
      next_url: null,
      novel_title: null,
    });

    applyTranslationChunkToReviewContent(reviewContent, {
      paragraph_id: 'title',
      text: '번역 제목',
      is_complete: true,
    });
    applyTranslationChunkToReviewContent(reviewContent, {
      paragraph_id: 'subtitle',
      text: '번역 부제',
      is_complete: true,
    });
    applyTranslationChunkToReviewContent(reviewContent, {
      paragraph_id: 'p-2',
      text: '둘째 문단 번역',
      is_complete: true,
    });

    expect(buildCharacterDictionaryReviewTexts(reviewContent)).toEqual({
      originals: ['原題', '副題', '一段落', '二段落'],
      translateds: ['번역 제목', '번역 부제', '', '둘째 문단 번역'],
    });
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

    const update = await markViewedChapter(invokeMock as never, 'kakuyomu', 'review-work', 3);
    const skipped = await markViewedChapter(invokeMock as never, 'kakuyomu', 'review-work', 0);

    expect(invokeMock).toHaveBeenCalledTimes(1);
    expect(invokeMock).toHaveBeenCalledWith('mark_episode_viewed', {
      site: 'kakuyomu',
      novelId: 'review-work',
      chapterNumber: 3,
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
