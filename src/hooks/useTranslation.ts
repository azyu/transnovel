import { useState, useCallback } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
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
  
  const setChapterList = useSeriesStore((s) => s.setChapterList);
  const setBatchProgress = useSeriesStore((s) => s.setBatchProgress);
  const markWatchlistEpisodeViewed = useSeriesStore((s) => s.markWatchlistEpisodeViewed);
  
  const language = useUIStore((s) => s.language);
  const showError = useUIStore((s) => s.showError);
  const showToast = useUIStore((s) => s.showToast);
  
  const addDebugLog = useDebugStore((s) => s.addDebugLog);
  
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const localeMessages = getMessages(language);
  const translationStatusMessages = localeMessages.translation.translation;

  const getCharacterDictionary = useCallback(async (site: string, novelId: string) => {
    return invoke<CharacterDictionaryEntry[]>('get_novel_character_dictionary', {
      site,
      novelId,
    });
  }, []);

  const saveCharacterDictionary = useCallback(async (
    site: string,
    novelId: string,
    entries: CharacterDictionaryEntry[],
  ) => {
    return resetSensitiveInvoke<{ cleared_cache: boolean }>('save_novel_character_dictionary', {
      site,
      novelId,
      entries,
    });
  }, []);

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

    const existingEntries = await getCharacterDictionary(chapter.site, chapter.novelId);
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

    const entries = filterNewProperNounEntries(existingEntries, extractedEntries);
    if (entries.length === 0 || !isCurrentChapter()) {
      return;
    }

    setPendingCharacterDictionaryReview({
      site: chapter.site,
      novel_id: chapter.novelId,
      chapter_number: chapter.chapterNumber,
      entries,
    });
    showToast(`새 고유명사 후보 ${entries.length}개를 확인해주세요.`);
  }, [getCharacterDictionary, setPendingCharacterDictionaryReview, showToast]);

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
    setLoading(true);
    setError(null);
    try {
      const content = await loadChapterContent(url);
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
      });

      await markChapterViewed(content);

      try {
         const list = await getChapterList(url, content);
         const completedChapters = await invoke<number[]>('get_completed_chapters', { site: content.site, novelId: content.novel_id });
         const chaptersWithStatus = list.chapters.map(ch => ({
           ...ch,
           status: completedChapters.includes(ch.number) ? 'completed' as const : ch.status,
         }));
         setChapterList(chaptersWithStatus);
      } catch (e) {
          console.log("Could not fetch chapter list", e);
      }

    } catch (err) {
      const errMsg = err instanceof Error ? err.message : String(err);
      setError(errMsg);
      showError('챕터 파싱 실패', errMsg);
      console.error(err);
    } finally {
      setLoading(false);
    }
  }, [markChapterViewed, setChapterContent, setChapterList, showError]);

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
    
    setLoading(true);
    setError(null);
    
    try {
      const content = await loadChapterContent(url);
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
      });

      const reviewChapter = useTranslationStore.getState().chapter;
      await markChapterViewed(content);

      let loadedChapters: Chapter[] | undefined;
      try {
        const list = await getChapterList(url, content);
        loadedChapters = list.chapters;
        setChapterList(loadedChapters);
      } catch (e) {
        console.log("Could not fetch chapter list", e);
      }

      setLoading(false);
      setBatchProgress(null);
      setIsTranslating(true);
      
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

      const unlistenComplete = await listen<{ success: boolean; total: number; failed_count: number; input_tokens: number; output_tokens: number }>('translation-complete', async (event) => {
        const { success, total, failed_count, input_tokens, output_tokens } = event.payload;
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
          try {
            const completedChapters = await invoke<number[]>('get_completed_chapters', {
              site: content.site,
              novelId: content.novel_id,
            });
            const currentChapterList = useSeriesStore.getState().chapterList;
            if (currentChapterList === loadedChapters && currentChapterList.length > 0) {
              const updatedChapters = currentChapterList.map((ch: Chapter) => ({
                ...ch,
                status: completedChapters.includes(ch.number) ? 'completed' as const : ch.status,
              }));
              setChapterList(updatedChapters);
            }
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
        if (result.success) {
          void maybePrepareCharacterDictionaryReview(reviewChapter, allTexts, result.translated).catch((err) => {
            addDebugLog('warn', `Character dictionary candidate extraction skipped: ${err}`);
          });
        }
      } catch (err) {
        addDebugLog('error', `Translation error: ${err}`);
        unlistenChunk();
        unlistenFailed();
        unlistenError();
        unlistenComplete();
        unlistenCache();
        unlistenDebugApi();
        setIsTranslating(false);
        throw err;
      }

    } catch (err) {
      const errMsg = err instanceof Error ? err.message : String(err);
      setError(errMsg);
      showError('번역 실패', errMsg);
      console.error(err);
      setLoading(false);
      setIsTranslating(false);
    }
  }, [markChapterViewed, setChapterContent, setChapterList, setBatchProgress, setIsTranslating, updateParagraphTranslation, updateTitleTranslation, showError, showToast, setFailedParagraphIndices, clearFailedParagraphIndices, addDebugLog, maybePrepareCharacterDictionaryReview, translationStatusMessages]);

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
          setIsTranslating(false);
          setBatchProgress(null);
      } catch (err) {
          const errMsg = String(err);
          setError(errMsg);
          showError(translationStatusMessages.stopFailed, errMsg);
      }
  }, [setIsTranslating, showError, setBatchProgress, translationStatusMessages]);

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

  const retryFailedParagraphs = useCallback(async (signal?: AbortSignal) => {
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
    let failureReported = false;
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

    setBatchProgress(null);
    setIsTranslating(true);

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
        failureReported = event.payload.failed_indices.length > 0;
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

      // A stopped run reports no failure list. Keep only indices without a confirmed delivery.
      unlisteners.push(await listen('translation-complete', () => {
        const remaining = untranslatedIndices();
        finishRetry(remaining);
        if (failureReported && remaining.length > 0 && isRetryChapter()) {
          showError('일부 번역 실패', `${remaining.length}개 항목이 여전히 실패했습니다.`);
        }
      }));

      if (signal?.aborted || !isRetryChapter()) {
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
    }
  }, [setBatchProgress, setIsTranslating, updateParagraphTranslation, updateTitleTranslation, showError, setFailedParagraphIndices, addDebugLog, translationStatusMessages]);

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
