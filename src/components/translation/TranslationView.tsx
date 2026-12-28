import { useEffect, useRef, useState, useCallback } from 'react';
import { invoke } from '../../platform/client';
import { message } from '@tauri-apps/plugin-dialog';
import { isWeb } from '../../platform/runtime';
import { UrlInput } from './UrlInput';
import { saveUrlHistory } from '../../utils/urlHistory';
import { ParagraphList } from './ParagraphList';
import { CharacterDictionaryModal } from './CharacterDictionaryModal';
import { SaveModal, type SaveResult } from './SaveModal';
import { Button } from '../common/Button';
import { DebugPanel } from '../common/DebugPanel';
import { useWatchlist } from '../../hooks/useWatchlist';
import { useViewSettings } from '../../hooks/useViewSettings';
import { useUIStore } from '../../stores/uiStore';
import { useSeriesStore } from '../../stores/seriesStore';
import { useTranslationStore } from '../../stores/translationStore';
import { getMessages } from '../../i18n';
import { buildWatchlistWorkUrl, isWatchlistSupportedSite } from '../../utils/watchlist';
import {
  mergeCharacterDictionaryEntries,
  resolveCharacterDictionaryTarget,
  useTranslation,
} from '../../hooks/useTranslation';
import type { CharacterDictionaryEntry, CharacterDictionaryReview } from '../../types';

interface DictionaryWork {
  site: string;
  novelId: string;
}

interface DictionarySession extends DictionaryWork {
  generation: number;
  entries: CharacterDictionaryEntry[] | null;
  resetRevision: string | null;
  review: CharacterDictionaryReview | null;
  isSaving?: boolean;
}

const isSameDictionaryWork = (left: DictionaryWork | null, right: DictionaryWork | null) =>
  left?.site === right?.site && left?.novelId === right?.novelId;

export const TranslationView: React.FC = () => {
  const theme = useUIStore((s) => s.theme);
  const language = useUIStore((s) => s.language);
  const showError = useUIStore((s) => s.showError);
  const setTab = useUIStore((s) => s.setTab);
  const showToast = useUIStore((s) => s.showToast);
  const watchlistItems = useSeriesStore((s) => s.watchlistItems);
  const batchProgress = useSeriesStore((s) => s.batchProgress);
  const chapter = useTranslationStore((s) => s.chapter);
  const translatedTitle = useTranslationStore((s) => s.translatedTitle);
  const translatedSubtitle = useTranslationStore((s) => s.translatedSubtitle);
  const paragraphIds = useTranslationStore((s) => s.paragraphIds);
  const translatedCount = useTranslationStore((s) => s.translatedCount);
  const isTranslating = useTranslationStore((s) => s.isTranslating);
  const setUrl = useTranslationStore((s) => s.setUrl);
  const failedParagraphIndices = useTranslationStore((s) => s.failedParagraphIndices);
  const pendingCharacterDictionaryReview = useTranslationStore((s) => s.pendingCharacterDictionaryReview);
  const setPendingCharacterDictionaryReview = useTranslationStore((s) => s.setPendingCharacterDictionaryReview);
  const cancelUnsentTranslation = useTranslationStore((s) => s.cancelUnsentTranslation);

  const { parseAndTranslate, retryFailedParagraphs, getCharacterDictionary, saveCharacterDictionary } = useTranslation();
  const { addWatchlistItem } = useWatchlist();
  const { config: viewConfig } = useViewSettings();
  const [apiConfigured, setApiConfigured] = useState<boolean | null>(null);
  const [showSaveModal, setShowSaveModal] = useState(false);
  const [dictionarySession, setDictionarySession] = useState<DictionarySession | null>(null);
  // Generation of the session that is being saved. Read by handlers that can run before the re-render.
  const savingDictionaryGeneration = useRef<number | null>(null);
  const [addingWatchlist, setAddingWatchlist] = useState(false);
  const [retrying, setRetrying] = useState(false);
  const [isStopping, setIsStopping] = useState(false);
  const isDark = theme === 'dark';
  const localeMessages = getMessages(language);
  const scrollContainerRef = useRef<HTMLDivElement>(null);
  const apiConfigRequestGeneration = useRef(0);
  const dictionaryGeneration = useRef(0);
  const apiConfigStatusId = 'translation-llm-config-status';
  const hasCurrentDictionarySession = dictionarySession !== null
    && isSameDictionaryWork(dictionarySession, chapter)
    && (!dictionarySession.review || dictionarySession.review === pendingCharacterDictionaryReview);
  const dictionaryLoading = hasCurrentDictionarySession && dictionarySession.entries === null;
  const manualDictionaryActive = hasCurrentDictionarySession && !dictionarySession.review;
  
  const isTranslationComplete = 
    translatedCount === paragraphIds.length && 
    failedParagraphIndices.length === 0 &&
    paragraphIds.length > 0;
  const hasPrimaryActions =
    isTranslating ||
    (
      translatedCount === paragraphIds.length &&
      paragraphIds.length > 0 &&
      Boolean(chapter?.prevUrl || chapter?.nextUrl)
    );
  const isAlreadyInWatchlist = chapter
    ? watchlistItems.some((item) => item.site === chapter.site && item.novelId === chapter.novelId)
    : false;
  const titleLayoutClass = viewConfig.displayLayout === 'sideBySide'
    ? 'grid grid-cols-1 md:grid-cols-2 gap-4 md:gap-8'
    : 'space-y-3';
  const originalTitleVisible = viewConfig.showOriginal || !translatedTitle;
  const translatedTitleVisible = Boolean(translatedTitle);
  const originalTitleColor = isDark ? 'text-slate-400' : 'text-slate-500';
  const originalSubtitleColor = isDark ? 'text-slate-500' : 'text-slate-400';
  const progressValue = Math.min(Math.max(translatedCount, 0), paragraphIds.length);

  useEffect(() => {
    if (isTranslating) return;
    let cancelled = false;
    queueMicrotask(() => {
      if (!cancelled) setIsStopping(false);
    });
    return () => {
      cancelled = true;
    };
  }, [isTranslating]);

  const checkApiConfig = useCallback(async () => {
    const requestGeneration = ++apiConfigRequestGeneration.current;

    try {
      const settings = await invoke<{ key: string; value: string }[]>('get_settings');
      const activeModelId = settings.find(s => s.key === 'active_model_id')?.value;
      let hasValidConfig = false;

      if (activeModelId) {
        const modelsJson = settings.find(s => s.key === 'llm_models')?.value;
        const providersJson = settings.find(s => s.key === 'llm_providers')?.value;

        let models: { id: string; providerId: string }[] = [];
        let providers: { id: string }[] = [];

        try { models = modelsJson ? JSON.parse(modelsJson) : []; } catch { models = []; }
        try { providers = providersJson ? JSON.parse(providersJson) : []; } catch { providers = []; }

        const model = models.find(m => m.id === activeModelId);
        hasValidConfig = !!model && providers.some(p => p.id === model.providerId);
      }

      if (requestGeneration === apiConfigRequestGeneration.current) {
        setApiConfigured(hasValidConfig);
      }
    } catch {
      if (requestGeneration === apiConfigRequestGeneration.current) {
        setApiConfigured(false);
      }
    }
  }, []);

  useEffect(() => {
    const handleSettingsChange = () => {
      setApiConfigured(null);
      void checkApiConfig();
    };
    queueMicrotask(handleSettingsChange);
    window.addEventListener('settings-changed', handleSettingsChange);
    return () => window.removeEventListener('settings-changed', handleSettingsChange);
  }, [checkApiConfig]);

  const handleStop = async () => {
    setIsStopping(true);
    if (cancelUnsentTranslation()) {
      // A prefetch of this chapter can be running. The backend ends the background work
      // and then rejects the Stop, because the interactive job does not exist yet.
      if (!isWeb) void invoke('stop_translation').catch(() => {});
      return;
    }
    try {
      await invoke('stop_translation');
    } catch (err) {
      setIsStopping(false);
      showError(localeMessages.translation.translation.stopFailed, String(err));
    }
  };

  const handlePrevChapter = async () => {
    if (!chapter?.prevUrl) return;
    setUrl(chapter.prevUrl);
    saveUrlHistory('url_history_chapter', chapter.prevUrl, {
      novelTitle: chapter.novelTitle ?? undefined,
      chapterNumber: chapter.chapterNumber > 0 ? chapter.chapterNumber - 1 : undefined,
      title: chapter.title,
    });
    scrollContainerRef.current?.scrollTo({ top: 0, behavior: 'instant' });
    await parseAndTranslate(chapter.prevUrl);
  };

  const handleNextChapter = async () => {
    if (!chapter?.nextUrl) return;
    setUrl(chapter.nextUrl);
    saveUrlHistory('url_history_chapter', chapter.nextUrl, {
      novelTitle: chapter.novelTitle ?? undefined,
      chapterNumber: chapter.chapterNumber > 0 ? chapter.chapterNumber + 1 : undefined,
      title: chapter.title,
    });
    scrollContainerRef.current?.scrollTo({ top: 0, behavior: 'instant' });
    await parseAndTranslate(chapter.nextUrl);
  };

  const handleSaveWithDialog = async (format: 'txt' | 'html' | 'md', includeOriginal: boolean): Promise<SaveResult> => {
    const chapterContent = useTranslationStore.getState().getChapterContent();
    if (!chapterContent) return 'failed';
    try {
      const path = await invoke<string>('save_chapter_with_dialog', {
        request: {
          title: chapterContent.translatedTitle || chapterContent.title,
          subtitle: chapterContent.translatedSubtitle || chapterContent.subtitle,
          paragraphs: chapterContent.paragraphs.map((p: { original: string; translated?: string }) => ({
            original: p.original,
            translated: p.translated,
          })),
          format,
          include_original: includeOriginal,
        },
      });
      if (isWeb) {
        showToast(localeMessages.common.web.download);
        return 'success';
      }
      const successMessage = localeMessages.translation.saveResult.successMessage(path);
      // The file is written, so a dialog that cannot open is not a failed save.
      await message(successMessage, {
        title: localeMessages.translation.saveResult.successTitle,
      }).catch(() => showToast(successMessage));
      return 'success';
    } catch (err) {
      const errorMessage = String(err);
      if (isWeb) {
        showError(localeMessages.translation.saveResult.failureTitle, errorMessage);
        return 'failed';
      }
      // The exact text from export.rs: a localized OS error can also contain '취소'.
      if (errorMessage === '저장이 취소되었습니다.') return 'cancelled';
      await message(localeMessages.translation.saveResult.failureMessage(String(err)), {
        title: localeMessages.translation.saveResult.failureTitle,
        kind: 'error',
      });
      return 'failed';
    }
  };

  const nextDictionaryGeneration = useCallback(() => ++dictionaryGeneration.current, []);

  const startDictionarySession = useCallback((
    target: DictionaryWork,
    review: CharacterDictionaryReview | null,
  ) => {
    const session: DictionarySession = {
      ...target,
      generation: nextDictionaryGeneration(),
      entries: review?.entries ?? null,
      resetRevision: review?.reset_revision ?? null,
      review,
    };
    setDictionarySession(session);
    return session;
  }, [nextDictionaryGeneration]);

  const clearDictionarySession = useCallback(() => {
    nextDictionaryGeneration();
    setDictionarySession(null);
  }, [nextDictionaryGeneration]);

  useEffect(() => {
    const unsubscribe = useTranslationStore.subscribe((state, previous) => {
      if (!isSameDictionaryWork(state.chapter, previous.chapter)) {
        clearDictionarySession();
      }
    });
    return () => {
      unsubscribe();
      nextDictionaryGeneration();
    };
  }, [clearDictionarySession, nextDictionaryGeneration]);

  useEffect(() => {
    // A review can arrive while the user is editing. Keep it pending until the manual session closes.
    if (manualDictionaryActive) return;
    const target = resolveCharacterDictionaryTarget('review', null, pendingCharacterDictionaryReview);
    if (!target || !pendingCharacterDictionaryReview) return;

    let cancelled = false;
    const generation = dictionaryGeneration.current;
    queueMicrotask(() => {
      const state = useTranslationStore.getState();
      if (
        cancelled
        || generation !== dictionaryGeneration.current
        || pendingCharacterDictionaryReview !== state.pendingCharacterDictionaryReview
        || !isSameDictionaryWork(state.chapter, target)
      ) return;

      startDictionarySession(target, pendingCharacterDictionaryReview);
    });
    return () => {
      cancelled = true;
    };
  }, [manualDictionaryActive, pendingCharacterDictionaryReview, startDictionarySession]);

  const isCurrentDictionarySession = (session: DictionarySession) => {
    const state = useTranslationStore.getState();
    return session.generation === dictionaryGeneration.current
      && isSameDictionaryWork(state.chapter, session)
      && (!session.review || session.review === state.pendingCharacterDictionaryReview);
  };

  const handleOpenDictionary = async () => {
    const target = resolveCharacterDictionaryTarget('manual', chapter, null);
    if (!target || !isSameDictionaryWork(useTranslationStore.getState().chapter, target)) return;

    const session = startDictionarySession(target, null);
    try {
      const dictionary = await getCharacterDictionary(session.site, session.novelId);
      if (isCurrentDictionarySession(session)) {
        setDictionarySession({ ...session, ...dictionary });
      }
    } catch (err) {
      if (isCurrentDictionarySession(session)) {
        clearDictionarySession();
        showError(localeMessages.translation.dictionary.loadFailed, String(err));
      }
    }
  };

  const handleCloseDictionary = (session: DictionarySession) => {
    // Closing a review releases the next chapter prefetch, which the save would outdate.
    if (savingDictionaryGeneration.current === session.generation || !isCurrentDictionarySession(session)) return;

    clearDictionarySession();
    if (session.review) {
      setPendingCharacterDictionaryReview(null);
    }
  };

  const handleSaveDictionary = async (session: DictionarySession, entries: CharacterDictionaryEntry[]) => {
    if (!isCurrentDictionarySession(session) || savingDictionaryGeneration.current === session.generation) return;

    savingDictionaryGeneration.current = session.generation;
    setDictionarySession({ ...session, isSaving: true });
    try {
      const entriesToSave = session.review
        ? mergeCharacterDictionaryEntries(
            (await getCharacterDictionary(session.site, session.novelId)).entries,
            entries,
          )
        : entries;
      if (!isCurrentDictionarySession(session)) return;

      // The revision of the session and not of the read above: a review can be older than a reset.
      await saveCharacterDictionary(session.site, session.novelId, entriesToSave, session.resetRevision);
      if (!isCurrentDictionarySession(session)) return;

      savingDictionaryGeneration.current = null;
      handleCloseDictionary(session);
      showToast(localeMessages.translation.dictionary.saveSuccess);
    } catch (err) {
      if (isCurrentDictionarySession(session)) {
        setDictionarySession({ ...session, isSaving: false });
        showError(localeMessages.translation.dictionary.saveFailed, err instanceof Error ? err.message : String(err));
      }
    } finally {
      if (savingDictionaryGeneration.current === session.generation) savingDictionaryGeneration.current = null;
    }
  };

  const handleAddToWatchlist = async () => {
    if (!chapter || !isWatchlistSupportedSite(chapter.site)) {
      showError(
        localeMessages.translation.watchlist.addFailed,
        localeMessages.translation.watchlist.unsupportedSite,
      );
      return;
    }

    const workUrl = buildWatchlistWorkUrl(chapter.site, chapter.novelId);
    if (!workUrl) {
      showError(
        localeMessages.translation.watchlist.addFailed,
        localeMessages.translation.watchlist.buildUrlFailed,
      );
      return;
    }

    setAddingWatchlist(true);
    try {
      await addWatchlistItem(workUrl);
    } catch (err) {
      showError(localeMessages.translation.watchlist.addFailed, String(err));
    } finally {
      setAddingWatchlist(false);
    }
  };

  return (
    <div className="h-full flex flex-col max-w-7xl mx-auto w-full">
      {!batchProgress && (isStopping || isTranslating) && (
        <div role="status" aria-live="polite" aria-atomic="true" className="sr-only">
          {isStopping ? localeMessages.translation.translation.stopping : localeMessages.translation.translation.inProgress}
        </div>
      )}
      {apiConfigured === null && (
        <p
          id={apiConfigStatusId}
          role="status"
          aria-live="polite"
          aria-atomic="true"
          className="sr-only"
        >
          {localeMessages.translation.llmConfig.checking}
        </p>
      )}
      {apiConfigured === false && (
        <div className="mx-6 mt-6 p-4 bg-yellow-500/10 border border-yellow-500/30 rounded-lg flex items-start gap-3">
          <svg aria-hidden="true" className="w-5 h-5 text-yellow-500 flex-shrink-0 mt-0.5" fill="none" stroke="currentColor" viewBox="0 0 24 24">
            <path strokeLinecap="round" strokeLinejoin="round" strokeWidth={2} d="M12 9v2m0 4h.01m-6.938 4h13.856c1.54 0 2.502-1.667 1.732-3L13.732 4c-.77-1.333-2.694-1.333-3.464 0L3.34 16c-.77 1.333.192 3 1.732 3z" />
          </svg>
          <div>
            <p className="text-yellow-500 font-medium">{localeMessages.translation.llmConfig.requiredTitle}</p>
            <p
              id={apiConfigStatusId}
              role="status"
              aria-live="polite"
              aria-atomic="true"
              className="text-yellow-500/80 text-sm mt-1"
            >
              {isWeb ? localeMessages.common.web.hostSettings : localeMessages.translation.llmConfig.requiredDescription}
            </p>
            {!isWeb && (
              <Button className="mt-3" size="sm" onClick={() => setTab('settings')}>
                {localeMessages.translation.llmConfig.openSettings}
              </Button>
            )}
          </div>
        </div>
      )}
      
      <div className="p-3 pb-0 sm:p-6 sm:pb-0">
        <UrlInput
          historyKey="url_history_chapter"
          translationEnabled={apiConfigured === true}
          {...(apiConfigured === true ? {} : { submissionBlockedReasonId: apiConfigStatusId })}
        />
      </div>

      <div ref={scrollContainerRef} className="min-h-0 flex-1 overflow-auto p-2 sm:p-6">
        {chapter ? (
          <div className="space-y-8">
            <header className={`border-b pb-6 ${isDark ? 'border-slate-700' : 'border-slate-200'}`}>
              <div data-testid="chapter-title-layout" className={titleLayoutClass}>
                {originalTitleVisible && (
                  <div>
                    <h1
                      data-testid="chapter-original-title"
                      className={`text-2xl font-bold break-words ${translatedTitleVisible ? originalTitleColor : isDark ? 'text-white' : 'text-slate-900'}`}
                    >
                      {chapter.title}
                    </h1>
                    {chapter.subtitle && (
                      <h2
                        data-testid="chapter-original-subtitle"
                        className={`text-xl mt-2 break-words ${translatedSubtitle ? originalSubtitleColor : isDark ? 'text-slate-300' : 'text-slate-600'}`}
                      >
                        {chapter.subtitle}
                      </h2>
                    )}
                  </div>
                )}
                {translatedTitleVisible && (
                  <div>
                    <h1
                      data-testid="chapter-translated-title"
                      className={`text-2xl font-bold break-words ${isDark ? 'text-white' : 'text-slate-900'}`}
                    >
                      {translatedTitle}
                    </h1>
                    {translatedSubtitle && (
                      <h2
                        data-testid="chapter-translated-subtitle"
                        className={`text-xl mt-2 break-words ${isDark ? 'text-slate-300' : 'text-slate-600'}`}
                      >
                        {translatedSubtitle}
                      </h2>
                    )}
                  </div>
                )}
              </div>
            </header>

            <ParagraphList />
          </div>
        ) : (
          <div className={`h-full flex flex-col items-center justify-center space-y-4 opacity-50 ${isDark ? 'text-slate-500' : 'text-slate-400'}`}>
            <svg className="w-16 h-16" fill="none" stroke="currentColor" viewBox="0 0 24 24">
              <path strokeLinecap="round" strokeLinejoin="round" strokeWidth={1.5} d="M12 6.253v13m0-13C10.832 5.477 9.246 5 7.5 5S4.168 5.477 3 6.253v13C4.168 18.477 5.754 18 7.5 18s3.332.477 4.5 1.253m0-13C13.168 5.477 14.754 5 16.5 5c1.747 0 3.332.477 4.5 1.253v13C19.832 18.477 18.247 18 16.5 18c-1.746 0-3.332.477-4.5 1.253" />
            </svg>
            <p>{localeMessages.translation.urlInput.emptyState}</p>
          </div>
        )}
      </div>

      {chapter && (
        <div className={`shrink-0 grid grid-cols-1 gap-2 lg:grid-cols-[minmax(0,1fr)_auto] lg:items-center py-4 px-6 border-t backdrop-blur w-full max-w-7xl mx-auto z-10 ${isDark ? 'border-slate-700 bg-slate-900/80' : 'border-slate-200 bg-white/80'}`}>
          <div className="min-w-0 flex flex-wrap items-center gap-2 lg:gap-4">
            <Button
              className="shrink-0 whitespace-nowrap"
              variant="secondary"
              onClick={handleAddToWatchlist}
              isLoading={addingWatchlist}
              disabled={
                isTranslating ||
                retrying ||
                !chapter ||
                !isWatchlistSupportedSite(chapter.site) ||
                isAlreadyInWatchlist
              }
            >
              {localeMessages.translation.addToWatchlist}
            </Button>
            <Button className="shrink-0 whitespace-nowrap" variant="secondary" onClick={() => setShowSaveModal(true)} disabled={isTranslating || retrying || !isTranslationComplete}>
              {localeMessages.common.actions.save}
            </Button>
            <Button className="shrink-0 whitespace-nowrap" variant="secondary" onClick={handleOpenDictionary} disabled={isTranslating || retrying || dictionaryLoading}>
              {dictionaryLoading ? localeMessages.translation.dictionary.loading : localeMessages.translation.dictionary.open}
            </Button>
            {failedParagraphIndices.length > 0 && !isTranslating && (
              <div className="min-w-0 flex flex-wrap items-center gap-2 lg:gap-4">
                <span className="text-sm text-red-500">
                  {localeMessages.translation.translation.failedItems(failedParagraphIndices.length)}
                </span>
                <Button
                  className="shrink-0 whitespace-nowrap"
                  variant="secondary"
                  onClick={async () => {
                    setRetrying(true);
                    try {
                      await retryFailedParagraphs();
                    } finally {
                      setRetrying(false);
                    }
                  }}
                  disabled={retrying}
                >
                  {retrying ? localeMessages.translation.translation.retrying : localeMessages.translation.translation.retry}
                </Button>
              </div>
            )}
          </div>
          {hasPrimaryActions && (
            <div className="min-w-0 flex flex-wrap items-center justify-end gap-2 lg:gap-4">
              {isTranslating ? (
                <>
                  {!batchProgress && (
                    <div
                      role="progressbar"
                      aria-label={localeMessages.translation.translation.progressLabel}
                      aria-valuemin={0}
                      {...(paragraphIds.length > 0
                        ? {
                            'aria-valuemax': paragraphIds.length,
                            'aria-valuenow': progressValue,
                            'aria-valuetext': `${progressValue} / ${paragraphIds.length}`,
                          }
                        : {})}
                      className={`flex items-center gap-2 px-3 py-1.5 rounded-full text-sm font-medium ${isDark ? 'bg-blue-500/20 text-blue-400' : 'bg-blue-100 text-blue-700'}`}
                    >
                      <svg aria-hidden="true" className="w-4 h-4 animate-spin" viewBox="0 0 24 24" fill="none">
                        <circle className="opacity-25" cx="12" cy="12" r="10" stroke="currentColor" strokeWidth="4" />
                        <path className="opacity-75" fill="currentColor" d="M4 12a8 8 0 018-8V0C5.373 0 0 5.373 0 12h4zm2 5.291A7.962 7.962 0 014 12H0c0 3.042 1.135 5.824 3 7.938l3-2.647z" />
                      </svg>
                      <span>
                        {progressValue} / {paragraphIds.length}
                      </span>
                    </div>
                  )}
                  <Button
                    className="shrink-0 whitespace-nowrap"
                    variant="danger"
                    onClick={handleStop}
                    isLoading={isStopping}
                  >
                    {localeMessages.translation.translation.stop}
                  </Button>
                </>
              ) : translatedCount === paragraphIds.length && paragraphIds.length > 0 ? (
                <div className="flex flex-wrap items-center gap-2 lg:gap-4">
                  {chapter.prevUrl && (
                    <Button className="shrink-0 whitespace-nowrap" variant="secondary" onClick={handlePrevChapter}>
                      {localeMessages.translation.navigation.prevChapter}
                    </Button>
                  )}
                  {chapter.nextUrl && (
                    <Button className="shrink-0 whitespace-nowrap" onClick={handleNextChapter}>
                      {localeMessages.translation.navigation.nextChapter}
                    </Button>
                  )}
                </div>
              ) : null}
            </div>
          )}
        </div>
      )}

      <div className="fixed bottom-0 left-0 right-0 z-20">
        <DebugPanel />
      </div>

      <SaveModal
        isOpen={showSaveModal}
        onClose={() => setShowSaveModal(false)}
        onSave={handleSaveWithDialog}
      />
      {hasCurrentDictionarySession && dictionarySession.entries && (
        <CharacterDictionaryModal
          key={dictionarySession.generation}
          isOpen
          title={dictionarySession.review
            ? localeMessages.translation.dictionary.reviewTitle
            : localeMessages.translation.dictionary.manualTitle}
          description={dictionarySession.review
            ? localeMessages.translation.dictionary.reviewDescription
            : localeMessages.translation.dictionary.manualDescription}
          entries={dictionarySession.entries}
          saveLabel={dictionarySession.review
            ? localeMessages.translation.dictionary.reviewSaveLabel
            : localeMessages.translation.dictionary.manualSaveLabel}
          isSaving={dictionarySession.isSaving}
          onClose={() => handleCloseDictionary(dictionarySession)}
          onSave={(entries) => handleSaveDictionary(dictionarySession, entries)}
        />
      )}
    </div>
  );
};
