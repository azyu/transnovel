import { useState, useCallback, useRef } from 'react';
import { invoke, listen } from '../platform/client';
import { isWeb } from '../platform/runtime';
import { useTranslationStore } from '../stores/translationStore';
import { useSeriesStore } from '../stores/seriesStore';
import { useUIStore } from '../stores/uiStore';
import { useDebugStore } from '../stores/debugStore';
import { getMessages } from '../i18n';
import { useUpdateStore } from '../stores/updateStore';
import type { AppUpdateStatus } from '../stores/updateStore';
import type {
  Chapter,
  ChapterContent,
  CharacterDictionary,
  CharacterDictionaryEntry,
  CharacterDictionaryReview,
  ExportRequest,
  TranslationChunk,
  WatchlistViewedUpdate,
} from '../types';
import { isResetAllRunning, resetSensitiveInvoke } from '../utils/resetAllGate';
import { syncKakuyomuWatchlist } from './useWatchlist';

export const isUpdateInstallationActive = (status: AppUpdateStatus): boolean =>
  status === 'downloading' || status === 'installing';

export const markViewedChapter = async (
  invokeFn: typeof invoke,
  site: string,
  novelId: string,
  chapterNumber?: number,
  episodeId?: string,
): Promise<WatchlistViewedUpdate | null> => {
  if (!chapterNumber || chapterNumber < 1 || (site === 'kakuyomu' && !episodeId)) {
    return null;
  }

  return invokeFn<WatchlistViewedUpdate>('mark_episode_viewed', {
    site,
    novelId,
    chapterNumber,
    ...(episodeId && { episodeId }),
  });
};

/**
 * Asks the backend to translate the chapter that follows `after` in the background.
 * Resolves to false when there is no next chapter, the prefetch setting is off, or
 * `after` is no longer stored as completed.
 */
export const requestChapterPrefetch = async (
  invokeFn: typeof invoke,
  nextUrl: string | null | undefined,
  after: { site: string; novelId: string; chapterNumber: number; episodeId?: string },
): Promise<boolean> => {
  if (!nextUrl) {
    return false;
  }

  return invokeFn<boolean>('prefetch_chapter_translation', { url: nextUrl, after });
};

const loadChapterContent = async (url: string) => {
  try {
    return await resetSensitiveInvoke<ChapterContent>('parse_chapter', { url });
  } catch (error) {
    // The catalog can commit before the body fetch fails. Keep the original fetch error.
    if (!isResetAllRunning() && useSeriesStore.getState().watchlistItems.some((item) => item.site === 'kakuyomu')) {
      const work = await invoke<Pick<ChapterContent, 'site' | 'novel_id'>>('parse_url', { url }).catch(() => null);
      if (work?.site === 'kakuyomu') void syncKakuyomuWatchlist(work.novel_id);
    }
    throw error;
  }
};

const getChapterList = async (url: string, content: ChapterContent) => {
  const list = await resetSensitiveInvoke<{ chapters: Chapter[] }>('get_chapter_list', { url });
  if (content.site === 'kakuyomu') void syncKakuyomuWatchlist(content.novel_id);
  return list;
};

const formatTokenCount = (count: number): string => {
  if (count >= 1000) {
    return `${(count / 1000).toFixed(1)}k`;
  }
  return count.toString();
};

const isAutoProperNounDictionaryEnabled = async (): Promise<boolean> => {
  const settings = await invoke<{ key: string; value: string }[]>('get_settings');
  const setting = settings.find((entry) => entry.key === 'auto_proper_noun_dictionary_enabled');
  return setting ? setting.value !== 'false' : true;
};

const normalizeDictionaryKey = (entry: CharacterDictionaryEntry): string => {
  const source = entry.source_text.trim().toLowerCase();
  const reading = (entry.reading ?? '').trim().toLowerCase();
  return `${source}::${reading}`;
};

export const filterNewProperNounEntries = (
  existingEntries: CharacterDictionaryEntry[],
  extractedEntries: CharacterDictionaryEntry[],
): CharacterDictionaryEntry[] => {
  const existingKeys = new Set(existingEntries.map(normalizeDictionaryKey));
  const seenKeys = new Set<string>();

  return extractedEntries.filter((entry) => {
    const sourceText = entry.source_text.trim();
    const reading = (entry.reading ?? '').trim();
    const targetName = entry.target_name.trim();
    if (!sourceText || !reading || !targetName) {
      return false;
    }

    const key = normalizeDictionaryKey(entry);
    if (existingKeys.has(key) || seenKeys.has(key)) {
      return false;
    }

    seenKeys.add(key);
    return true;
  });
};

export const mergeCharacterDictionaryEntries = (
  existingEntries: CharacterDictionaryEntry[],
  reviewedEntries: CharacterDictionaryEntry[],
): CharacterDictionaryEntry[] => {
  const mergedEntries = [...existingEntries];
  const entryIndexes = new Map(
    existingEntries.map((entry, index) => [normalizeDictionaryKey(entry), index]),
  );

  for (const entry of reviewedEntries) {
    const key = normalizeDictionaryKey(entry);
    const existingIndex = entryIndexes.get(key);

    if (existingIndex === undefined) {
      entryIndexes.set(key, mergedEntries.length);
      mergedEntries.push(entry);
      continue;
    }

    mergedEntries[existingIndex] = entry;
  }

  return mergedEntries;
};

interface StreamingTranslationResult {
  translated: string[];
  success: boolean;
}

export const resolveCharacterDictionaryTarget = (
  dictionaryMode: 'review' | 'manual',
  chapter: { site: string; novelId: string } | null,
  pendingReview: CharacterDictionaryReview | null,
): { site: string; novelId: string } | null => {
  if (dictionaryMode === 'review') {
    if (!pendingReview) {
      return null;
    }

    return {
      site: pendingReview.site,
      novelId: pendingReview.novel_id,
    };
  }

  if (!chapter) {
    return null;
  }

  return {
    site: chapter.site,
    novelId: chapter.novelId,
  };
};

export const useTranslation = () => {
  const setChapterContent = useTranslationStore((s) => s.setChapterContent);
  const setIsTranslating = useTranslationStore((s) => s.setIsTranslating);
  const updateParagraphTranslation = useTranslationStore((s) => s.updateParagraphTranslation);
  const updateTitleTranslation = useTranslationStore((s) => s.updateTitleTranslation);
  const setFailedParagraphIndices = useTranslationStore((s) => s.setFailedParagraphIndices);
  const clearFailedParagraphIndices = useTranslationStore((s) => s.clearFailedParagraphIndices);
  const setPendingCharacterDictionaryReview = useTranslationStore((s) => s.setPendingCharacterDictionaryReview);
  const beginChapterLoad = useTranslationStore((s) => s.beginChapterLoad);
  const beginUnsentTranslation = useTranslationStore((s) => s.beginUnsentTranslation);
  
  const setChapterList = useSeriesStore((s) => s.setChapterList);
  const setBatchProgress = useSeriesStore((s) => s.setBatchProgress);
  const markWatchlistEpisodeViewed = useSeriesStore((s) => s.markWatchlistEpisodeViewed);
  
  const language = useUIStore((s) => s.language);
  const showError = useUIStore((s) => s.showError);
  const showToast = useUIStore((s) => s.showToast);
  
  const addDebugLog = useDebugStore((s) => s.addDebugLog);
  
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  // The last load started by this hook instance, which owns `loading`.
  const ownLoadIdRef = useRef(0);
  const localeMessages = getMessages(language);
  const translationStatusMessages = localeMessages.translation.translation;

  const getCharacterDictionary = useCallback(async (site: string, novelId: string) => {
    return invoke<CharacterDictionary>('get_novel_character_dictionary', {
      site,
      novelId,
    });
  }, []);

  const saveCharacterDictionary = useCallback(async (
    site: string,
    novelId: string,
    entries: CharacterDictionaryEntry[],
    resetRevision: string | null,
  ) => {
    const outcome = await resetSensitiveInvoke<'saved' | 'refused'>('save_novel_character_dictionary', {
      site,
      novelId,
      entries,
      resetRevision,
    });
    if (outcome === 'refused') {
      throw new Error(localeMessages.translation.dictionary.saveRefused);
    }
  }, [localeMessages]);

  const maybePrepareCharacterDictionaryReview = useCallback(async (
    chapter: ReturnType<typeof useTranslationStore.getState>['chapter'],
    originals: string[],
    translateds: string[],
  ) => {
    const isCurrentChapter = () => useTranslationStore.getState().chapter === chapter;
    if (!chapter || chapter.chapterNumber <= 0 || !isCurrentChapter()
      || translateds.length !== originals.length || translateds.every((text) => !text.trim())
      || originals.some((text, index) => text.trim() !== '' && !translateds[index].trim())) {
      return;
    }
    if (!(await isAutoProperNounDictionaryEnabled()) || !isCurrentChapter()) return;

    const stored = await getCharacterDictionary(chapter.site, chapter.novelId);
    if (!isCurrentChapter()) return;

    const extractedEntries = await invoke<CharacterDictionaryEntry[]>('extract_character_dictionary_candidates', {
      request: {
        site: chapter.site,
        novelId: chapter.novelId,
        chapterNumber: chapter.chapterNumber,
        title: chapter.title,
        subtitle: chapter.subtitle || null,
        originals,
        translateds,
      },
    });

    const entries = filterNewProperNounEntries(stored.entries, extractedEntries);
    if (entries.length === 0 || !isCurrentChapter()) {
      return;
    }

    setPendingCharacterDictionaryReview({
      site: chapter.site,
      novel_id: chapter.novelId,
      chapter_number: chapter.chapterNumber,
      entries,
      reset_revision: stored.resetRevision,
    });
    showToast(`새 고유명사 후보 ${entries.length}개를 확인해주세요.`);
  }, [getCharacterDictionary, setPendingCharacterDictionaryReview, showToast]);

  const refreshCompletedChapters = useCallback(async (site: string, novelId: string) => {
    const previousChapterList = useSeriesStore.getState().chapterList;
    const completedChapters = await invoke<number[]>('get_completed_chapters', { site, novelId });
    // The reader can have opened another work, or loaded a newer list, during the read.
    const current = useTranslationStore.getState().chapter;
    const isSameWork = current?.site === site && current.novelId === novelId;
    const currentChapterList = useSeriesStore.getState().chapterList;
    if (isSameWork && currentChapterList === previousChapterList && currentChapterList.length > 0) {
      setChapterList(currentChapterList.map((ch: Chapter) => ({
        ...ch,
        status: completedChapters.includes(ch.number) ? 'completed' as const : ch.status,
      })));
    }
    return completedChapters;
  }, [setChapterList]);

  // Runs in the background and never raises an error toast: the chapter on screen is
  // already complete, and the next one is translated normally if the prefetch fails.
  const prefetchNextChapter = useCallback((
    site: string,
    novelId: string,
    chapterNumber: number,
    episodeId: string | undefined,
    nextUrl: string | null,
  ) => {
    if (
      isWeb
      || isUpdateInstallationActive(useUpdateStore.getState().status)
      || useTranslationStore.getState().prefetchChoice === false
      // The stored value, which the backend reads, is not the selection that is shown.
      || useTranslationStore.getState().prefetchUnsaved
    ) {
      return;
    }

    void requestChapterPrefetch(invoke, nextUrl, {
      site,
      novelId,
      chapterNumber,
      ...(episodeId && { episodeId }),
    })
      .then(async (prefetched) => {
        if (!prefetched) {
          return;
        }
        addDebugLog('info', `Next chapter prefetched: ${nextUrl}`);
        const current = useTranslationStore.getState().chapter;
        if (current?.site === site && current.novelId === novelId) {
          await refreshCompletedChapters(site, novelId);
        }
      })
      .catch((err) => {
        addDebugLog('warn', `Next chapter prefetch failed: ${err}`);
      });
  }, [addDebugLog, refreshCompletedChapters]);

  // Runs after a chapter became fully translated, by its first run or by a retry.
  const finishCompletedChapter = useCallback(async ({
    site,
    novelId,
    nextUrl,
    loadId,
    completedChapter,
    beforePrefetch,
  }: {
    site: string;
    novelId: string;
    nextUrl: string | null;
    loadId: number;
    completedChapter: ReturnType<typeof useTranslationStore.getState>['chapter'];
    beforePrefetch?: () => Promise<void>;
  }) => {
    // A successful translation is not always stored as completed, for example when a
    // substitution rule removed a paragraph.
    let storedChapters: number[] | null = null;
    try {
      storedChapters = await refreshCompletedChapters(site, novelId);
    } catch (err) {
      addDebugLog('error', `Failed to refresh completed chapters: ${err}`);
    }

    await beforePrefetch?.();

    if (!nextUrl || !completedChapter || !storedChapters) return;
    // The list holds current positions, and a Kakuyomu episode can move after it was opened.
    // The backend checks the completion of an episode by its ID.
    if (!completedChapter.episodeId && !storedChapters.includes(completedChapter.chapterNumber)) return;

    // Saving reviewed dictionary entries changes the translation context, which
    // would throw away a prefetch started now, so wait until no review is open.
    // Then prefetch only if this load is still the active one and its chapter is
    // still on screen. Loading any chapter, this one included, replaces the object.
    const prefetchWhenReviewIsClosed = (state: ReturnType<typeof useTranslationStore.getState>) => {
      if (
        state.chapterLoadId !== loadId
        || state.chapter !== completedChapter
        || state.prefetchRequestedLoadId === loadId
      ) {
        return true;
      }
      if (state.pendingCharacterDictionaryReview !== null) {
        return false;
      }
      // Claim first: the store update runs the subscribers again.
      useTranslationStore.setState({ prefetchRequestedLoadId: loadId });
      prefetchNextChapter(site, novelId, completedChapter.chapterNumber, completedChapter.episodeId, nextUrl);
      return true;
    };
    if (!prefetchWhenReviewIsClosed(useTranslationStore.getState())) {
      const unsubscribeReview = useTranslationStore.subscribe((state) => {
        if (prefetchWhenReviewIsClosed(state)) {
          unsubscribeReview();
        }
      });
    }
  }, [addDebugLog, prefetchNextChapter, refreshCompletedChapters]);

  const markChapterViewed = useCallback(async (content: ChapterContent) => {
    try {
      const update = await markViewedChapter(
        resetSensitiveInvoke, content.site, content.novel_id, content.chapter_number, content.episode_id,
      );
      if (update) {
        markWatchlistEpisodeViewed(
          update.site, update.novelId, update.chapterNumber, update.remainingNewEpisodeCount, content.episode_id,
        );
      }
    } finally {
      // Parsing commits a catalog before the separate chapter-list request can finish or fail.
      if (content.site === 'kakuyomu') void syncKakuyomuWatchlist(content.novel_id);
    }
  }, [markWatchlistEpisodeViewed]);

  const parseChapter = useCallback(async (url: string) => {
    const loadId = beginChapterLoad();
    ownLoadIdRef.current = loadId;
    // The latest load wins: an older one stops after whichever await it is in.
    const isSuperseded = () => useTranslationStore.getState().chapterLoadId !== loadId;
    setLoading(true);
    setError(null);
    try {
      const content = await loadChapterContent(url);
      if (isSuperseded()) return;
      setChapterContent({
        site: content.site,
        novel_id: content.novel_id,
        novel_title: content.novel_title,
        chapter_number: content.chapter_number,
        episode_id: content.episode_id,
        content_hash: content.content_hash,
        title: content.title,
        subtitle: content.subtitle,
        paragraphs: content.paragraphs.map((p, index) => ({
          id: `p-${index + 1}`,
          original: p,
          isSpacer: p.trim() === '',
        })),
        prev_url: content.prev_url,
        next_url: content.next_url,
        source_url: url,
        load_id: loadId,
      });

      await markChapterViewed(content);
      if (isSuperseded()) return;

      try {
         const list = await getChapterList(url, content);
         if (isSuperseded()) return;
         const completedChapters = await invoke<number[]>('get_completed_chapters', { site: content.site, novelId: content.novel_id });
         const chaptersWithStatus = list.chapters.map(ch => ({
           ...ch,
           status: completedChapters.includes(ch.number) ? 'completed' as const : ch.status,
         }));
         if (isSuperseded()) return;
         setChapterList(chaptersWithStatus);
      } catch (e) {
          console.log("Could not fetch chapter list", e);
      }

    } catch (err) {
      if (isSuperseded()) return;
      const errMsg = err instanceof Error ? err.message : String(err);
      setError(errMsg);
      showError('챕터 파싱 실패', errMsg);
      console.error(err);
    } finally {
      if (ownLoadIdRef.current === loadId) setLoading(false);
    }
  }, [beginChapterLoad, markChapterViewed, setChapterContent, setChapterList, showError]);

  const parseAndTranslate = useCallback(async (url: string) => {
    if (useTranslationStore.getState().isTranslating) {
      showError('번역 진행 중', '현재 번역이 진행 중입니다. 완료 후 다시 시도해주세요.');
      return;
    }
    if (isUpdateInstallationActive(useUpdateStore.getState().status)) {
      showError(
        translationStatusMessages.updateInstallingTitle,
        translationStatusMessages.updateInstallingMessage,
      );
      return;
    }
    
    const loadId = beginChapterLoad();
    ownLoadIdRef.current = loadId;
    const isSuperseded = () => useTranslationStore.getState().chapterLoadId !== loadId;
    const finishLoading = () => {
      if (ownLoadIdRef.current === loadId) setLoading(false);
    };
    // Checked after every await that precedes the translation: the latest load wins, and a
    // translation that started meanwhile, such as a retry, must stay the only one.
    const mustAbandon = () => {
      if (isSuperseded()) {
        finishLoading();
        return true;
      }
      if (useTranslationStore.getState().isTranslating) {
        finishLoading();
        showError('번역 진행 중', '현재 번역이 진행 중입니다. 완료 후 다시 시도해주세요.');
        return true;
      }
      return false;
    };
    let ownsTranslation = false;
    setLoading(true);
    setError(null);
    
    try {
      const content = await loadChapterContent(url);
      if (mustAbandon()) return;
      const paragraphs = content.paragraphs.map((p, index) => ({
        id: `p-${index + 1}`,
        original: p,
        isSpacer: p.trim() === '',
      }));
      
      setChapterContent({
        site: content.site,
        novel_id: content.novel_id,
        novel_title: content.novel_title,
        chapter_number: content.chapter_number,
        episode_id: content.episode_id,
        content_hash: content.content_hash,
        title: content.title,
        subtitle: content.subtitle,
        paragraphs,
        prev_url: content.prev_url,
        next_url: content.next_url,
        source_url: url,
        load_id: loadId,
      });

      const loadedChapter = useTranslationStore.getState().chapter;
      await markChapterViewed(content);
      if (mustAbandon()) return;

      let list: { chapters: Chapter[] } | undefined;
      try {
        list = await getChapterList(url, content);
      } catch (e) {
        console.log("Could not fetch chapter list", e);
      }
      if (mustAbandon()) return;
      if (list) setChapterList(list.chapters);

      finishLoading();
      setBatchProgress(null);
      beginUnsentTranslation();
      ownsTranslation = true;
      
      // The completion event arrives before the command result, which the review needs.
      let finishReview: () => void = () => {};
      const reviewed = new Promise<void>((resolve) => {
        finishReview = resolve;
      });

      const unlistenChunk = await listen<TranslationChunk>('translation-chunk', (event) => {
        const paragraphId = event.payload.paragraph_id;
        addDebugLog('chunk', `[${paragraphId}] ${event.payload.text.length} characters`);
        
        if (event.payload.text.trim() === '') {
          addDebugLog('warn', `Empty translation received for [${paragraphId}]`);
        }
        
        if (paragraphId === 'title') {
          updateTitleTranslation(event.payload.text, undefined);
        } else if (paragraphId === 'subtitle') {
          updateTitleTranslation(undefined, event.payload.text);
        } else if (paragraphId.startsWith('p-')) {
          updateParagraphTranslation(paragraphId, event.payload.text);
        } else {
          addDebugLog('warn', `Unknown paragraph_id format: ${paragraphId}`);
        }
      });

      const unlistenFailed = await listen<{ failed_indices: number[]; total: number }>('translation-failed-paragraphs', (event) => {
        const failedIndices = event.payload.failed_indices;
        addDebugLog('warn', `Failed indices (original): [${failedIndices.join(', ')}]`);
        setFailedParagraphIndices(failedIndices);
        if (failedIndices.length > 0) {
          showError(
            '일부 번역 실패',
            translationStatusMessages.partialFailure(failedIndices.length)
          );
        }
      });

      const unlistenError = await listen<{ error_type: string; title: string; message: string; request_preview?: string; response_preview?: string }>('translation-error', (event) => {
        const { title, message, request_preview, response_preview } = event.payload;
        addDebugLog('error', `${title}: ${message}`);
        if (request_preview) {
          addDebugLog('error', `[Request] ${request_preview}`);
        }
        if (response_preview) {
          addDebugLog('error', `[Response] ${response_preview}`);
        }
        showError(title, message);
      });

      const unlistenComplete = await listen<{ success: boolean; stopped?: boolean; total: number; failed_count: number; input_tokens: number; output_tokens: number }>('translation-complete', async (event) => {
        const { success, stopped, total, failed_count, input_tokens, output_tokens } = event.payload;
        addDebugLog('complete', `Translation complete: ${success ? 'SUCCESS' : 'PARTIAL FAILURE'} (${total - failed_count}/${total})`);
        unlistenChunk();
        unlistenFailed();
        unlistenComplete();
        unlistenCache();
        unlistenError();
        unlistenDebugApi();
        setIsTranslating(false);
        
        if (success && (input_tokens > 0 || output_tokens > 0)) {
          showToast(
            translationStatusMessages.completeWithTokens(
              formatTokenCount(input_tokens),
              formatTokenCount(output_tokens),
            ),
          );
        } else if (success) {
          showToast(translationStatusMessages.completeFromCache);
        }
        
        if (content.chapter_number > 0 && success) {
          // Not awaited: it waits for the command result, which must not wait for this handler.
          void finishCompletedChapter({
            site: content.site,
            novelId: content.novel_id,
            nextUrl: stopped ? null : content.next_url,
            loadId,
            completedChapter: loadedChapter,
            beforePrefetch: () => reviewed,
          });
        } else if (stopped && content.chapter_number > 0) {
          addDebugLog('warn', `Chapter ${content.chapter_number} translation was stopped`);
          // A Stop can arrive after the complete result was saved.
          try {
            await refreshCompletedChapters(content.site, content.novel_id);
          } catch (err) {
            addDebugLog('error', `Failed to refresh completed chapters: ${err}`);
          }
        } else if (!success && content.chapter_number > 0) {
          addDebugLog('warn', `Chapter ${content.chapter_number} NOT marked as completed due to ${failed_count} failed translations`);
        }
      });

      const unlistenCache = await listen<{ paragraph_id: string; cache_hit: boolean; original_preview: string }>('debug-cache', (event) => {
        const { paragraph_id, cache_hit, original_preview } = event.payload;
        addDebugLog(
          cache_hit ? 'info' : 'info',
          `[${paragraph_id}] ${cache_hit ? '✓ cache hit' : '✗ cache miss'}: "${original_preview}${original_preview.length >= 30 ? '...' : ''}"`
        );
      });

      const unlistenDebugApi = await listen<{ type: string; provider: string; model?: string; status?: number; body: string }>('debug-api', (event) => {
        const { type, provider, model, status, body } = event.payload;
        if (type === 'request') {
          addDebugLog('info', `[API Request] ${provider}/${model}`);
          addDebugLog('info', body);
        } else if (type === 'warning') {
          addDebugLog('warn', `[${provider}] ${body}`);
        } else {
          const isSuccess = status && status >= 200 && status < 300;
          addDebugLog(isSuccess ? 'info' : 'error', `[API Response] ${provider} - Status ${status}`);
          addDebugLog(isSuccess ? 'info' : 'error', body);
        }
      });

      const removeListeners = () => {
        unlistenChunk();
        unlistenFailed();
        unlistenError();
        unlistenComplete();
        unlistenCache();
        unlistenDebugApi();
      };

      // Stop, or a newer load, while the listeners were being registered.
      const stopRequested = useTranslationStore.getState().takeUnsentStop();
      if (stopRequested || isSuperseded()) {
        removeListeners();
        setIsTranslating(false);
        return;
      }

      clearFailedParagraphIndices();

      const hasSubtitle = Boolean(content.subtitle);
      const allTexts = [
        content.title,
        ...(content.subtitle ? [content.subtitle] : []),
        ...content.paragraphs,
      ];

      addDebugLog('info', `${url} | Starting translation: ${allTexts.length} items (title + ${content.subtitle ? 'subtitle + ' : ''}${content.paragraphs.length} paragraphs)`);

      try {
        const result = await invoke<StreamingTranslationResult>('translate_paragraphs_streaming', {
          request: {
            site: content.site,
            novelId: content.novel_id,
            chapterNumber: content.chapter_number,
            ...(content.episode_id && { episodeId: content.episode_id }),
            contentHash: content.content_hash,
            paragraphs: allTexts,
            hasSubtitle,
          },
        });
        // Broadcast events can belong to another chapter. Only the command result identifies this translation.
        const review = result.success
          ? maybePrepareCharacterDictionaryReview(loadedChapter, allTexts, result.translated).catch((err) => {
              addDebugLog('warn', `Character dictionary candidate extraction skipped: ${err}`);
            })
          : Promise.resolve();
        void review.then(finishReview);
      } catch (err) {
        finishReview();
        addDebugLog('error', `Translation error: ${err}`);
        removeListeners();
        setIsTranslating(false);
        throw err;
      }

    } catch (err) {
      // Another translation can be running by now; only end the one this load started.
      if (ownsTranslation) setIsTranslating(false);
      finishLoading();
      if (isSuperseded()) return;
      const errMsg = err instanceof Error ? err.message : String(err);
      setError(errMsg);
      showError('번역 실패', errMsg);
      console.error(err);
    }
  }, [markChapterViewed, setChapterContent, setChapterList, setBatchProgress, setIsTranslating, updateParagraphTranslation, updateTitleTranslation, showError, showToast, setFailedParagraphIndices, clearFailedParagraphIndices, addDebugLog, maybePrepareCharacterDictionaryReview, refreshCompletedChapters, beginChapterLoad, beginUnsentTranslation, finishCompletedChapter, translationStatusMessages]);

  const translateText = useCallback(async (site: string, novelId: string, text: string, note?: string) => {
    if (isUpdateInstallationActive(useUpdateStore.getState().status)) {
      throw new Error(translationStatusMessages.updateInstallingMessage);
    }
    try {
      const result = await invoke<{ translated_text: string }>('translate_text', { site, novelId, text, note });
      return result.translated_text;
    } catch (err) {
      console.error("Translation failed:", err);
      throw err;
    }
  }, [translationStatusMessages.updateInstallingMessage]);

  const translateParagraphs = useCallback(async (site: string, novelId: string, paragraphs: string[], note?: string) => {
    if (isUpdateInstallationActive(useUpdateStore.getState().status)) {
      throw new Error(translationStatusMessages.updateInstallingMessage);
    }
    try {
      const result = await invoke<{ translated: string[] }>('translate_paragraphs', { site, novelId, paragraphs, note });
      return result.translated;
    } catch (err) {
      console.error("Translation failed:", err);
      throw err;
    }
  }, [translationStatusMessages.updateInstallingMessage]);

  const translateParagraphsStreaming = useCallback(async (
    site: string,
    novelId: string,
    paragraphs: string[],
    onChunk: (chunk: TranslationChunk) => void,
    onComplete: () => void,
    hasSubtitle?: boolean,
    note?: string
  ) => {
    if (isUpdateInstallationActive(useUpdateStore.getState().status)) {
      throw new Error(translationStatusMessages.updateInstallingMessage);
    }
    const unlistenChunk = await listen<TranslationChunk>('translation-chunk', (event) => {
      onChunk(event.payload);
    });
    
    const unlistenComplete = await listen<{ success: boolean; total: number; failed_count: number }>('translation-complete', () => {
      onComplete();
      unlistenChunk();
      unlistenComplete();
    });
    
    try {
      const result = await invoke<StreamingTranslationResult>('translate_paragraphs_streaming', {
        request: { site, novelId, paragraphs, hasSubtitle, note },
      });
      return result.translated;
    } catch (err) {
      unlistenChunk();
      unlistenComplete();
      console.error("Streaming translation failed:", err);
      throw err;
    }
  }, [translationStatusMessages.updateInstallingMessage]);

  const startBatchTranslation = useCallback(async (novelId: string, site: string, start: number, end: number, baseUrl: string) => {
      if (isUpdateInstallationActive(useUpdateStore.getState().status)) {
        showError(
          translationStatusMessages.updateInstallingTitle,
          translationStatusMessages.updateInstallingMessage,
        );
        return;
      }
      if (useTranslationStore.getState().isTranslating) {
        showError('번역 진행 중', '현재 번역이 진행 중입니다. 완료 후 다시 시도해주세요.');
        return;
      }
      
      try {
          setIsTranslating(true);
await invoke('start_batch_translation', { 
               request: { 
                   novelId, 
                   site, 
                   startChapter: start, 
                   endChapter: end,
                   baseUrl
               } 
           });
      } catch (err) {
          setIsTranslating(false);
          const errMsg = String(err);
          setError(errMsg);
          showError(translationStatusMessages.batchFailed, errMsg);
      }
  }, [setIsTranslating, showError, translationStatusMessages]);

  const stopBatchTranslation = useCallback(async () => {
    try {
      await invoke('stop_translation');
    } catch (err) {
      const errMsg = String(err);
      setError(errMsg);
      showError(translationStatusMessages.stopFailed, errMsg);
    }
  }, [showError, translationStatusMessages]);

  const pauseBatchTranslation = useCallback(async () => {
      try {
          await invoke('pause_translation');
      } catch (err) {
          const errMsg = String(err);
          setError(errMsg);
          showError(translationStatusMessages.pauseFailed, errMsg);
      }
  }, [showError, translationStatusMessages]);

  const resumeBatchTranslation = useCallback(async () => {
      try {
          await invoke('resume_translation');
      } catch (err) {
          const errMsg = String(err);
          setError(errMsg);
          showError('번역 재개 실패', errMsg);
      }
  }, [showError]);

  const retryFailedParagraphs = useCallback(async () => {
    if (isUpdateInstallationActive(useUpdateStore.getState().status)) {
      showError(
        translationStatusMessages.updateInstallingTitle,
        translationStatusMessages.updateInstallingMessage,
      );
      return;
    }
    const retryChapter = useTranslationStore.getState().chapter;
    const chapterContent = useTranslationStore.getState().getChapterContent();
    const failedOriginalIndices = useTranslationStore.getState().failedParagraphIndices;
    
    if (!chapterContent || !failedOriginalIndices.length || useTranslationStore.getState().isTranslating) return;

    const hasSubtitle = Boolean(chapterContent.subtitle);
    
    const retryTexts: string[] = [];
    const retryIndices: number[] = [];
    
    failedOriginalIndices.forEach((origIdx) => {
      if (origIdx === 0) {
        retryTexts.push(chapterContent.title);
      } else if (origIdx === 1 && hasSubtitle) {
        retryTexts.push(chapterContent.subtitle);
      } else {
        const paragraphIdx = hasSubtitle ? origIdx - 2 : origIdx - 1;
        const paragraph = chapterContent.paragraphs[paragraphIdx];
        if (!paragraph?.original) return;
        retryTexts.push(paragraph.original);
      }
      retryIndices.push(origIdx);
    });

    if (retryTexts.length === 0) return;

    // setChapterContent replaces the chapter object, so identity marks the chapter this retry belongs to.
    const isRetryChapter = () => useTranslationStore.getState().chapter === retryChapter;
    // The backend emits a chunk only for processed text it cached or returned as a final result, so a chunk confirms success.
    const translatedIndices = new Set<number>();
    let reportedFailures: number[] = [];
    let finished = false;
    const unlisteners: (() => void)[] = [];
    // The failed list stays untouched until the run ends; isTranslating hides the retry action meanwhile.
    const finishRetry = (remaining: number[]) => {
      if (finished) return;
      finished = true;
      unlisteners.forEach((unlisten) => unlisten());
      if (isRetryChapter()) {
        setFailedParagraphIndices(remaining);
        setIsTranslating(false);
      }
    };
    const untranslatedIndices = () => retryIndices.filter((index) => !translatedIndices.has(index));
    // The backend refuses the candidate extraction until the retry command has returned.
    let commandReturned: () => void = () => {};
    const returned = new Promise<void>((resolve) => {
      commandReturned = resolve;
    });

    setBatchProgress(null);
    beginUnsentTranslation();

    try {
      unlisteners.push(await listen<TranslationChunk>('translation-chunk', (event) => {
        if (!isRetryChapter() || !event.payload.is_complete || !event.payload.text.trim()) return;
        const paragraphId = event.payload.paragraph_id;

        let originalIdx: number;
        if (paragraphId === 'title') {
          originalIdx = 0;
        } else if (hasSubtitle && paragraphId === 'subtitle') {
          originalIdx = 1;
        } else if (/^p-[1-9]\d*$/.test(paragraphId)) {
          const pNum = Number(paragraphId.slice(2));
          originalIdx = hasSubtitle ? pNum + 1 : pNum;
        } else {
          return;
        }
        if (!retryIndices.includes(originalIdx)) return;
        translatedIndices.add(originalIdx);

        if (originalIdx === 0) {
          updateTitleTranslation(event.payload.text, undefined);
        } else if (originalIdx === 1 && hasSubtitle) {
          updateTitleTranslation(undefined, event.payload.text);
        } else {
          const paragraphIdx = hasSubtitle ? originalIdx - 2 : originalIdx - 1;
          updateParagraphTranslation(`p-${paragraphIdx + 1}`, event.payload.text);
        }
      }));

      unlisteners.push(await listen<{ failed_indices: number[]; total: number }>('translation-failed-paragraphs', (event) => {
        if (!isRetryChapter()) return;
        reportedFailures = event.payload.failed_indices;
      }));

      unlisteners.push(await listen<{ error_type: string; title: string; message: string; request_preview?: string; response_preview?: string }>('translation-error', (event) => {
        if (!isRetryChapter()) return;
        const { title, message, request_preview, response_preview } = event.payload;
        addDebugLog('error', `${title}: ${message}`);
        if (request_preview) {
          addDebugLog('error', `[Request] ${request_preview}`);
        }
        if (response_preview) {
          addDebugLog('error', `[Response] ${response_preview}`);
        }
        showError(title, message);
      }));

      // A run that was not stopped reports every index it left unfinished. An index with neither a
      // chunk nor a report needs no translation: a substitution rule removed the title or subtitle.
      // A stopped run reports nothing, so there each index without a confirmed delivery stays.
      unlisteners.push(await listen<{ success: boolean; stopped?: boolean }>('translation-complete', async (event) => {
        const { success, stopped } = event.payload;
        const isReported = !stopped && (success || reportedFailures.length > 0);
        const remaining = untranslatedIndices()
          .filter((index) => !isReported || reportedFailures.includes(index));
        finishRetry(remaining);
        if (reportedFailures.length > 0 && remaining.length > 0 && isRetryChapter()) {
          showError('일부 번역 실패', `${remaining.length}개 항목이 여전히 실패했습니다.`);
        }

        if (chapterContent.chapter_number <= 0) return;
        if (success && !stopped) {
          void finishCompletedChapter({
            site: chapterContent.site,
            novelId: chapterContent.novel_id,
            nextUrl: chapterContent.next_url,
            // The load of the chapter that is retried, not the active load: a navigation that
            // started before this retry must keep the retry from scheduling a prefetch.
            loadId: retryChapter?.loadId ?? 0,
            completedChapter: retryChapter,
            beforePrefetch: async () => {
              await returned;
              const completed = isRetryChapter() ? useTranslationStore.getState().getChapterContent() : null;
              if (!completed) return;
              try {
                await maybePrepareCharacterDictionaryReview(
                  retryChapter,
                  [completed.title, ...(hasSubtitle ? [completed.subtitle] : []), ...completed.paragraphs.map((p) => p.original)],
                  [
                    completed.translatedTitle ?? '',
                    ...(hasSubtitle ? [completed.translatedSubtitle ?? ''] : []),
                    ...completed.paragraphs.map((p) => p.translated ?? ''),
                  ],
                );
              } catch (err) {
                addDebugLog('warn', `Character dictionary candidate extraction skipped: ${err}`);
              }
            },
          });
        } else if (stopped) {
          // A Stop can arrive after the complete result was saved.
          try {
            await refreshCompletedChapters(chapterContent.site, chapterContent.novel_id);
          } catch (err) {
            addDebugLog('error', `Failed to refresh completed chapters: ${err}`);
          }
        }
      }));

      if (!isRetryChapter() || useTranslationStore.getState().takeUnsentStop()) {
        finishRetry(untranslatedIndices());
        return;
      }
      await invoke('translate_paragraphs_streaming', {
        request: {
          site: chapterContent.site,
          novelId: chapterContent.novel_id,
          chapterNumber: chapterContent.chapter_number,
          ...(chapterContent.episode_id && { episodeId: chapterContent.episode_id }),
          contentHash: chapterContent.content_hash,
          paragraphs: retryTexts,
          hasSubtitle,
          originalIndices: retryIndices,
        },
      });
    } catch (err) {
      finishRetry(untranslatedIndices());
      if (isRetryChapter()) showError('재시도 실패', String(err));
    } finally {
      commandReturned();
    }
  }, [setBatchProgress, updateParagraphTranslation, updateTitleTranslation, setIsTranslating, showError, setFailedParagraphIndices, addDebugLog, finishCompletedChapter, maybePrepareCharacterDictionaryReview, refreshCompletedChapters, beginUnsentTranslation, translationStatusMessages]);

  const exportNovel = useCallback(async (request: ExportRequest) => {
      try {
          await invoke('export_novel', { request });
      } catch (err) {
          const errMsg = String(err);
          setError(errMsg);
          showError('내보내기 실패', errMsg);
          throw err;
      }
  }, [showError]);

  return {
    loading,
    error,
    parseChapter,
    parseAndTranslate,
    translateText,
    translateParagraphs,
    translateParagraphsStreaming,
    getCharacterDictionary,
    saveCharacterDictionary,
    startBatchTranslation,
    stopBatchTranslation,
    pauseBatchTranslation,
    resumeBatchTranslation,
    retryFailedParagraphs,
    exportNovel
  };
};
