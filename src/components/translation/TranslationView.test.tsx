import { act, type ComponentProps } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { TranslationView } from './TranslationView';
import type { CharacterDictionaryModal } from './CharacterDictionaryModal';
import { Toast } from '../common/Toast';
import { messages } from '../../i18n';
import { useUIStore } from '../../stores/uiStore';
import { useSeriesStore } from '../../stores/seriesStore';
import { useTranslationStore } from '../../stores/translationStore';
import type { CharacterDictionary, CharacterDictionaryEntry, CharacterDictionaryReview } from '../../types';

const baseSettings = [
  { key: 'active_model_id', value: 'model-1' },
  { key: 'llm_models', value: JSON.stringify([{ id: 'model-1', providerId: 'provider-1' }]) },
  { key: 'llm_providers', value: JSON.stringify([{ id: 'provider-1' }]) },
];

let urlInputProps:
  | { translationEnabled?: boolean; submissionBlockedReasonId?: string }
  | null = null;
type DictionaryModalProps = ComponentProps<typeof CharacterDictionaryModal>;
let characterDictionaryModalProps: DictionaryModalProps | null = null;

function createDeferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((resolvePromise) => {
    resolve = resolvePromise;
  });
  return { promise, resolve };
}

const flushAsync = async () => {
  await Promise.resolve();
  await Promise.resolve();
  await Promise.resolve();
};

let getSettingsResponse: { key: string; value: string }[] = baseSettings;
const invokeMock = vi.fn(async (command: string) => {
  if (command === 'get_settings') {
    return getSettingsResponse;
  }

  return null;
});

vi.mock('@tauri-apps/api/core', () => ({
  invoke: (command: string) => invokeMock(command),
}));

vi.mock('@tauri-apps/plugin-dialog', () => ({
  message: vi.fn(async () => {}),
}));

vi.mock('./UrlInput', () => ({
  UrlInput: (props: { translationEnabled?: boolean; submissionBlockedReasonId?: string }) => {
    urlInputProps = props;
    return <div data-testid="url-input" />;
  },
}));

vi.mock('./ParagraphList', () => ({
  ParagraphList: () => <div data-testid="paragraph-list" />,
}));

vi.mock('./CharacterDictionaryModal', async (importOriginal) => {
  const { CharacterDictionaryModal: ActualModal } = await importOriginal<typeof import('./CharacterDictionaryModal')>();
  return {
    CharacterDictionaryModal: (props: DictionaryModalProps) => {
      characterDictionaryModalProps = props;
      return props.isOpen ? (
        <div data-testid="dictionary-modal">
          <ActualModal {...props} />
        </div>
      ) : null;
    },
  };
});

vi.mock('./SaveModal', () => ({
  SaveModal: () => null,
}));

vi.mock('../common/DebugPanel', () => ({
  DebugPanel: () => null,
}));

const addWatchlistItem = vi.fn(async () => {});
const retryFailedParagraphs = vi.fn<(signal?: AbortSignal) => Promise<void>>(async () => {});

vi.mock('../../hooks/useWatchlist', () => ({
  useWatchlist: () => ({
    addWatchlistItem,
  }),
}));

const getCharacterDictionary = vi.fn<
  (site: string, novelId: string) => Promise<CharacterDictionary>
>();
const saveCharacterDictionary = vi.fn<
  (site: string, novelId: string, entries: CharacterDictionaryEntry[], resetRevision: string | null) => Promise<void>
>();

vi.mock('../../hooks/useTranslation', async (importOriginal) => ({
  ...(await importOriginal<typeof import('../../hooks/useTranslation')>()),
  useTranslation: () => ({
    parseAndTranslate: vi.fn(async () => {}),
    retryFailedParagraphs,
    getCharacterDictionary,
    saveCharacterDictionary,
  }),
}));

describe('TranslationView', () => {

  let container: HTMLDivElement;
  let root: Root;
  let originalNavigationMessages: unknown;
  let originalDictionaryMessages: unknown;
  const stored = (entries: CharacterDictionaryEntry[]): CharacterDictionary => ({ entries, resetRevision: '7' });

  const openDictionary = async () => {
    const button = Array.from(container.querySelectorAll('button')).find(
      (button) => button.textContent === messages.translation.dictionary.open,
    );
    expect(button).toBeEnabled();
    await act(async () => {
      button?.click();
    });
  };

  beforeEach(() => {
    container = document.createElement('div');
    document.body.appendChild(container);
    root = createRoot(container);
    characterDictionaryModalProps = null;
    urlInputProps = null;
    getSettingsResponse = baseSettings;
    getCharacterDictionary.mockReset().mockResolvedValue(stored([]));
    saveCharacterDictionary.mockReset().mockResolvedValue(undefined);
    invokeMock.mockImplementation(async (command: string) => {
      if (command === 'get_settings') {
        return getSettingsResponse;
      }

      return null;
    });
    originalNavigationMessages = (messages.translation as { navigation?: unknown }).navigation;
    originalDictionaryMessages = (messages.translation as { dictionary?: unknown }).dictionary;

    useUIStore.setState({
      currentTab: 'translation',
      theme: 'dark',
      language: 'ko',
      toast: null,
    });

    useSeriesStore.setState({
      watchlistItems: [
        {
          site: 'nocturne',
          workUrl: 'https://novel18.syosetu.com/n0112ma/',
          novelId: 'n0112ma',
          title: '등록된 작품',
          author: '작가',
          lastKnownChapter: 4,
          lastCheckedAt: null,
          lastCheckStatus: 'ok',
          lastCheckError: null,
          newEpisodeCount: 0,
        },
      ],
      watchlistEpisodes: [],
      selectedWatchlistNovelId: null,
      isRefreshingWatchlist: false,
      watchlistLoaded: true,
      watchlistError: null,
      watchlistBadgeCount: 0,
      batchProgress: null,
    });

    useTranslationStore.setState({
      currentUrl: 'https://novel18.syosetu.com/n0112ma/2/',
      chapter: {
        site: 'nocturne',
        novelId: 'n0112ma',
        novelTitle: '등록된 작품',
        chapterNumber: 2,
        contentHash: 'test-content-hash',
        title: '2화',
        subtitle: '',
        prevUrl: 'https://novel18.syosetu.com/n0112ma/1/',
        nextUrl: 'https://novel18.syosetu.com/n0112ma/3/',
        sourceUrl: 'https://novel18.syosetu.com/n0112ma/2/',
      },
      translatedTitle: undefined,
      translatedSubtitle: undefined,
      paragraphIds: ['p-1'],
      paragraphById: {
        'p-1': {
          id: 'p-1',
          original: '원문',
          translated: '번역문',
        },
      },
      translatedCount: 1,
      isTranslating: false,
      failedParagraphIndices: [],
      pendingCharacterDictionaryReview: null,
    });
  });

  afterEach(() => {
    act(() => {
      root.unmount();
    });
    container.remove();
    (messages.translation as { navigation?: unknown }).navigation = originalNavigationMessages;
    (messages.translation as { dictionary?: unknown }).dictionary = originalDictionaryMessages;
    vi.clearAllMocks();
  });

  it('cancels a pending retry when stop is clicked before the command starts', async () => {
    let cancelled: boolean | undefined;
    let release!: () => void;
    retryFailedParagraphs.mockImplementationOnce(async () => {
      const store = useTranslationStore.getState();
      store.beginUnsentTranslation();
      await new Promise<void>((resolve) => { release = resolve; });
      cancelled = store.takeUnsentStop();
      store.setIsTranslating(false);
    });
    useTranslationStore.setState({ failedParagraphIndices: [1], isTranslating: false });
    const click = (label: string) => act(async () => {
      Array.from(container.querySelectorAll('button')).find((button) => button.textContent === label)!.click();
    });
    await act(async () => { root.render(<TranslationView />); });
    await click(messages.translation.translation.retry);
    await click(messages.translation.translation.stop);
    await act(async () => { release(); });
    expect(cancelled).toBe(true);
  });

  it('offers the retry action with the failed count only while no translation runs', async () => {
    const retryButton = () =>
      Array.from(container.querySelectorAll('button')).find(
        (button) => button.textContent === messages.translation.translation.retry,
      );
    useTranslationStore.setState({ failedParagraphIndices: [0, 4], isTranslating: false });

    await act(async () => {
      root.render(<TranslationView />);
    });

    expect(retryButton()).toBeDefined();
    expect(container.textContent).toContain(messages.translation.translation.failedItems(2));

    await act(async () => {
      useTranslationStore.setState({ isTranslating: true });
    });
    expect(retryButton()).toBeUndefined();

    await act(async () => {
      useTranslationStore.setState({ isTranslating: false, failedParagraphIndices: [] });
    });
    expect(retryButton()).toBeUndefined();
  });

  it('disables add-to-watchlist button when the current work is already registered', async () => {
    await act(async () => {
      root.render(<TranslationView />);
    });

    const addButton = Array.from(container.querySelectorAll('button')).find((button) =>
      button.textContent?.includes('관심작품에 추가'),
    );

    expect(addButton).toBeTruthy();
    expect(addButton).toHaveProperty('disabled', true);
  });

  it('renders chapter navigation labels from i18n messages', async () => {
    (messages.translation as { navigation?: unknown }).navigation = {
      prevChapter: 'Prev chapter sentinel',
      nextChapter: 'Next chapter sentinel',
    };

    await act(async () => {
      root.render(<TranslationView />);
    });

    expect(
      Array.from(container.querySelectorAll('button')).some((button) =>
        button.textContent?.includes('Prev chapter sentinel'),
      ),
    ).toBe(true);
    expect(
      Array.from(container.querySelectorAll('button')).some((button) =>
        button.textContent?.includes('Next chapter sentinel'),
      ),
    ).toBe(true);
  });

  it('passes dictionary modal copy from i18n messages', async () => {
    (messages.translation as { dictionary?: unknown }).dictionary = {
      ...(originalDictionaryMessages as Record<string, unknown>),
      reviewTitle: 'Dictionary review title sentinel',
      reviewDescription: 'Dictionary review description sentinel',
      manualTitle: 'Dictionary manual title sentinel',
      manualDescription: 'Dictionary manual description sentinel',
      reviewSaveLabel: 'Dictionary review save sentinel',
      manualSaveLabel: 'Dictionary manual save sentinel',
    };

    await act(async () => {
      root.render(<TranslationView />);
    });

    await openDictionary();

    expect(characterDictionaryModalProps).toMatchObject({
      title: 'Dictionary manual title sentinel',
      description: 'Dictionary manual description sentinel',
      saveLabel: 'Dictionary manual save sentinel',
    });
  });

  it.each([
    { site: 'nocturne', novelId: 'n0577ma' },
    { site: 'syosetu', novelId: 'n0112ma' },
  ])('discards an edit when a pending parse switches to $site/$novelId', async (target) => {
    const oldChapter = useTranslationStore.getState().chapter!;
    const originalEntries = [{ source_text: '葵', target_name: '아오이' }];
    getCharacterDictionary.mockResolvedValueOnce(stored(originalEntries));

    await act(async () => {
      root.render(<TranslationView />);
    });

    // URL submission leaves the old chapter visible until parsing completes.
    act(() => {
      useTranslationStore.getState().setUrl(`https://example.test/${target.site}/${target.novelId}`);
    });
    await openDictionary();
    expect(getCharacterDictionary).toHaveBeenCalledWith(oldChapter.site, oldChapter.novelId);
    expect(characterDictionaryModalProps?.entries).toEqual(originalEntries);
    const staleSave = characterDictionaryModalProps!.onSave;

    act(() => {
      useTranslationStore.setState({ chapter: { ...oldChapter, ...target } });
    });

    await act(async () => {
      if (container.querySelector('[data-testid="dictionary-modal"]')) {
        await characterDictionaryModalProps!.onSave(originalEntries);
      }
      await staleSave(originalEntries);
    });

    expect(saveCharacterDictionary).not.toHaveBeenCalled();
    expect(container.querySelector('[data-testid="dictionary-modal"]')).toBeNull();
  });

  it('keeps the new editor open when an earlier dictionary response arrives late', async () => {
    const oldChapter = useTranslationStore.getState().chapter!;
    const oldDictionary = createDeferred<CharacterDictionary>();
    const newEntries = [{ source_text: '桃', target_name: '모모' }];
    getCharacterDictionary.mockReturnValueOnce(oldDictionary.promise).mockResolvedValueOnce(stored(newEntries));

    await act(async () => {
      root.render(<TranslationView />);
    });
    await openDictionary();

    act(() => {
      useTranslationStore.setState({ chapter: { ...oldChapter, site: 'syosetu' } });
    });
    await openDictionary();

    await act(async () => {
      oldDictionary.resolve(stored([{ source_text: '葵', target_name: '아오이' }]));
    });

    expect(characterDictionaryModalProps?.entries).toEqual(newEntries);
    await act(async () => {
      await characterDictionaryModalProps!.onSave(newEntries);
    });
    expect(saveCharacterDictionary).toHaveBeenCalledExactlyOnceWith('syosetu', oldChapter.novelId, newEntries, '7');
  });

  it('discards a pending load even when the same work is reopened before React renders', async () => {
    const chapter = useTranslationStore.getState().chapter!;
    const dictionary = createDeferred<CharacterDictionary>();
    getCharacterDictionary.mockReturnValueOnce(dictionary.promise);

    await act(async () => root.render(<TranslationView />));
    await openDictionary();
    act(() => {
      useTranslationStore.setState({ chapter: { ...chapter, novelId: 'n0577ma' } });
      useTranslationStore.setState({ chapter: { ...chapter } });
    });
    await act(async () => {
      dictionary.resolve(stored([{ source_text: '葵', target_name: '아오이' }]));
    });

    expect(container.querySelector('[data-testid="dictionary-modal"]')).toBeNull();
    await openDictionary();
    expect(characterDictionaryModalProps?.entries).toEqual([]);
  });

  it('saves a manual edit when the current chapter is still part of the same work', async () => {
    const oldChapter = useTranslationStore.getState().chapter!;
    const editedEntries = [{ source_text: '葵', target_name: '아오이', note: '주인공' }];

    await act(async () => {
      root.render(<TranslationView />);
    });
    await openDictionary();
    act(() => {
      useTranslationStore.setState({ chapter: { ...oldChapter, chapterNumber: 3 } });
    });
    await act(async () => {
      await characterDictionaryModalProps!.onSave(editedEntries);
    });

    expect(saveCharacterDictionary).toHaveBeenCalledExactlyOnceWith(
      oldChapter.site,
      oldChapter.novelId,
      editedEntries,
      '7',
    );
    expect(container.querySelector('[data-testid="dictionary-modal"]')).toBeNull();
  });

  it.each(['save', 'cancel'])('keeps typed edits until manual %s when candidates arrive late', async (action) => {
    const chapter = useTranslationStore.getState().chapter!;
    const extraction = createDeferred<CharacterDictionaryEntry[]>();
    const candidates = [{ source_text: '桃', target_name: '모모', reading: 'もも' }];
    const reviewReady = extraction.promise.then((entries) => {
      useTranslationStore.getState().setPendingCharacterDictionaryReview({
        site: chapter.site,
        novel_id: chapter.novelId,
        chapter_number: chapter.chapterNumber,
        entries,
        reset_revision: '7',
      });
    });
    getCharacterDictionary.mockResolvedValueOnce(stored([{ source_text: '葵', target_name: '아오이' }]));
    await act(async () => root.render(<TranslationView />));
    await openDictionary();

    const targetName = () => Array.from(document.body.querySelectorAll('input')).find(
      (input) => input.placeholder === messages.translation.dictionaryModal.fields.targetName.placeholder,
    )!;
    const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!;
    act(() => {
      const input = targetName();
      setter.call(input, '수동으로 입력한 이름');
      input.dispatchEvent(new Event('input', { bubbles: true }));
    });
    expect(targetName()).toHaveValue('수동으로 입력한 이름');
    await act(async () => {
      extraction.resolve(candidates);
      await reviewReady;
    });

    expect(targetName()).toHaveValue('수동으로 입력한 이름');
    expect(useTranslationStore.getState().pendingCharacterDictionaryReview?.entries).toEqual(candidates);
    const label = action === 'save'
      ? messages.translation.dictionary.manualSaveLabel
      : messages.translation.dictionaryModal.actions.cancel;
    const button = Array.from(document.body.querySelectorAll('button')).find((item) => item.textContent === label);
    expect(button).toBeEnabled();
    await act(async () => button!.click());

    if (action === 'save') {
      expect(saveCharacterDictionary).toHaveBeenCalledExactlyOnceWith(chapter.site, chapter.novelId, [
        { source_text: '葵', target_name: '수동으로 입력한 이름' },
      ], '7');
    } else {
      expect(saveCharacterDictionary).not.toHaveBeenCalled();
    }
    expect(document.body.textContent).toContain(messages.translation.dictionary.reviewTitle);
    expect(targetName()).toHaveValue('모모');
    expect(useTranslationStore.getState().pendingCharacterDictionaryReview?.entries).toEqual(candidates);
  });

  it('merges and saves candidates for the active work', async () => {
    const chapter = useTranslationStore.getState().chapter!;
    const existingEntries = [{ source_text: '葵', target_name: '아오이' }];
    const candidates = [{ source_text: '桃', target_name: '모모' }];
    useTranslationStore.setState({
      pendingCharacterDictionaryReview: {
        site: chapter.site,
        novel_id: chapter.novelId,
        chapter_number: chapter.chapterNumber,
        entries: candidates,
        reset_revision: '6',
      },
    });
    getCharacterDictionary.mockResolvedValueOnce(stored(existingEntries));

    await act(async () => {
      root.render(<TranslationView />);
    });
    expect(characterDictionaryModalProps).toMatchObject({ isOpen: true, entries: candidates });
    await act(async () => {
      await characterDictionaryModalProps!.onSave(candidates);
    });

    expect(saveCharacterDictionary).toHaveBeenCalledExactlyOnceWith(
      chapter.site,
      chapter.novelId,
      [...existingEntries, ...candidates],
      '6',
    );
    expect(useTranslationStore.getState().pendingCharacterDictionaryReview).toBeNull();
    expect(container.querySelector('[data-testid="dictionary-modal"]')).toBeNull();
  });

  it('rejects a review save that is still loading the dictionary when the work changes', async () => {
    const oldChapter = useTranslationStore.getState().chapter!;
    const oldEntries = [{ source_text: '葵', target_name: '아오이' }];
    const oldDictionary = createDeferred<CharacterDictionary>();
    const oldReview = {
      site: oldChapter.site,
      novel_id: oldChapter.novelId,
      chapter_number: oldChapter.chapterNumber,
      entries: oldEntries,
      reset_revision: '7',
    };
    const newReview: CharacterDictionaryReview = {
      ...oldReview,
      site: 'syosetu',
      entries: [{ source_text: '桃', target_name: '모모' }],
    };
    useTranslationStore.setState({ pendingCharacterDictionaryReview: oldReview });
    getCharacterDictionary.mockReturnValueOnce(oldDictionary.promise);

    await act(async () => {
      root.render(<TranslationView />);
    });
    expect(characterDictionaryModalProps?.isOpen).toBe(true);
    await act(async () => {
      void characterDictionaryModalProps!.onSave(oldEntries);
    });
    expect(getCharacterDictionary).toHaveBeenCalledExactlyOnceWith(oldReview.site, oldReview.novel_id);

    await act(async () => {
      useTranslationStore.setState({
        chapter: { ...oldChapter, site: newReview.site },
        pendingCharacterDictionaryReview: newReview,
      });
    });
    await act(async () => {
      oldDictionary.resolve(stored([]));
    });

    expect(saveCharacterDictionary).not.toHaveBeenCalled();
    expect(container.querySelector('[data-testid="dictionary-modal"]')).toBeInTheDocument();
    expect(characterDictionaryModalProps).toMatchObject({ isOpen: true, entries: newReview.entries });
    expect(useTranslationStore.getState().pendingCharacterDictionaryReview).toBe(newReview);
  });

  it('keeps the next review open when an earlier submitted save completes', async () => {
    const oldChapter = useTranslationStore.getState().chapter!;
    const oldSave = createDeferred<void>();
    const oldEntries = [{ source_text: '葵', target_name: '아오이' }];
    const newReview: CharacterDictionaryReview = {
      site: 'syosetu',
      novel_id: oldChapter.novelId,
      chapter_number: oldChapter.chapterNumber,
      entries: [{ source_text: '桃', target_name: '모모' }],
      reset_revision: '7',
    };
    saveCharacterDictionary.mockReturnValueOnce(oldSave.promise);

    await act(async () => {
      root.render(<TranslationView />);
    });
    await openDictionary();
    await act(async () => {
      void characterDictionaryModalProps!.onSave(oldEntries);
    });
    expect(saveCharacterDictionary).toHaveBeenCalledExactlyOnceWith(
      oldChapter.site,
      oldChapter.novelId,
      oldEntries,
      '7',
    );

    await act(async () => {
      useTranslationStore.setState({
        chapter: { ...oldChapter, site: newReview.site },
        pendingCharacterDictionaryReview: newReview,
      });
    });
    await act(async () => {
      oldSave.resolve(undefined);
    });

    expect(container.querySelector('[data-testid="dictionary-modal"]')).toBeInTheDocument();
    expect(characterDictionaryModalProps).toMatchObject({ isOpen: true, entries: newReview.entries });
    expect(useTranslationStore.getState().pendingCharacterDictionaryReview).toBe(newReview);
    expect(useUIStore.getState().toast).toBeNull();
  });

  it('renders original and translated titles with matching sizes in side-by-side layout', async () => {
    getSettingsResponse = [
      ...baseSettings,
      { key: 'view_config', value: JSON.stringify({ displayLayout: 'sideBySide', showOriginal: true }) },
    ];
    useTranslationStore.setState({
      chapter: {
        site: 'nocturne',
        novelId: 'n0112ma',
        novelTitle: '등록된 작품',
        chapterNumber: 2,
        contentHash: 'test-content-hash',
        title: '原文タイトル',
        subtitle: '原文サブタイトル',
        prevUrl: null,
        nextUrl: null,
        sourceUrl: 'https://novel18.syosetu.com/n0112ma/2/',
      },
      translatedTitle: '번역 제목',
      translatedSubtitle: '번역 부제목',
    });

    await act(async () => {
      root.render(<TranslationView />);
    });

    await act(async () => {
      await Promise.resolve();
    });

    const layout = container.querySelector('[data-testid="chapter-title-layout"]');
    const originalTitle = container.querySelector('[data-testid="chapter-original-title"]');
    const translatedTitle = container.querySelector('[data-testid="chapter-translated-title"]');
    const originalSubtitle = container.querySelector('[data-testid="chapter-original-subtitle"]');
    const translatedSubtitle = container.querySelector('[data-testid="chapter-translated-subtitle"]');

    expect(layout?.className).toContain('md:grid-cols-2');
    expect(originalTitle?.className).toContain('text-2xl');
    expect(translatedTitle?.className).toContain('text-2xl');
    expect(originalSubtitle?.className).toContain('text-xl');
    expect(translatedSubtitle?.className).toContain('text-xl');
  });

  it('renders original and translated titles in stacked layout', async () => {
    getSettingsResponse = [
      ...baseSettings,
      { key: 'view_config', value: JSON.stringify({ displayLayout: 'stacked', showOriginal: true }) },
    ];
    useTranslationStore.setState({
      translatedTitle: '번역 제목',
      translatedSubtitle: '번역 부제목',
    });

    await act(async () => {
      root.render(<TranslationView />);
    });

    await act(async () => {
      await Promise.resolve();
    });

    const layout = container.querySelector('[data-testid="chapter-title-layout"]');

    expect(layout?.className).toContain('space-y-3');
    expect(layout?.className).not.toContain('md:grid-cols-2');
    expect(container.textContent).toContain('2화');
    expect(container.textContent).toContain('번역 제목');
  });

  it('announces translation start once and exposes visible progress values without paragraph live regions', async () => {
    useTranslationStore.setState({
      isTranslating: true,
      translatedCount: 1,
      paragraphIds: ['p-1', 'p-2'],
    });

    await act(async () => {
      root.render(<TranslationView />);
    });

    const status = container.querySelector('[role="status"]');
    const progress = container.querySelector('[role="progressbar"]');
    expect(status?.textContent).toContain('번역 중');
    expect(status).toHaveAttribute('aria-live', 'polite');
    expect(progress).toHaveAttribute('aria-label', '번역 진행률');
    expect(progress).toHaveAttribute('aria-valuenow', '1');
    expect(progress).toHaveAttribute('aria-valuemax', '2');
    expect(container.querySelectorAll('[aria-live]').length).toBe(1);
  });

  it('defers batch announcement ownership to the global header status', async () => {
    useTranslationStore.setState({
      isTranslating: true,
      translatedCount: 1,
      paragraphIds: ['p-1', 'p-2'],
    });
    useSeriesStore.setState({
      batchProgress: {
        current_chapter: 1,
        total_chapters: 2,
        chapter_title: '제1화',
        status: 'translating',
      },
    });

    await act(async () => {
      root.render(<TranslationView />);
    });

    expect(container.querySelector('[role="status"]')).toBeNull();
    expect(container.querySelector('[role="progressbar"]')).toBeNull();
    const actionLabels = Array.from(container.querySelectorAll('button')).map((button) => button.textContent);
    expect(actionLabels).toContain(messages.translation.translation.stop);
    expect(actionLabels).not.toContain(messages.translation.navigation.prevChapter);
    expect(actionLabels).not.toContain(messages.translation.navigation.nextChapter);
  });

  it('keeps batch stopping announcements owned by the global header', async () => {
    let resolveStop!: () => void;
    const stopPromise = new Promise<void>((resolve) => {
      resolveStop = resolve;
    });
    invokeMock.mockImplementation(async (command: string) => {
      if (command === 'get_settings') return getSettingsResponse;
      if (command === 'stop_translation') {
        await stopPromise;
        return null;
      }
      return null;
    });
    useTranslationStore.setState({ isTranslating: true });
    useSeriesStore.setState({
      batchProgress: {
        current_chapter: 1,
        total_chapters: 2,
        chapter_title: '제1화',
        status: 'translating',
      },
    });

    await act(async () => {
      root.render(<TranslationView />);
    });

    const stopButton = Array.from(container.querySelectorAll('button')).find(
      (button) => button.textContent === messages.translation.translation.stop,
    ) as HTMLButtonElement;

    await act(async () => {
      stopButton.dispatchEvent(new MouseEvent('click', { bubbles: true }));
      await Promise.resolve();
    });

    expect(stopButton).toHaveAttribute('aria-busy', 'true');
    expect(container.querySelector('[role="status"]')).toBeNull();

    await act(async () => {
      resolveStop();
      await stopPromise;
    });
  });

  it('keeps translation progress indeterminate until paragraph IDs are available', async () => {
    useTranslationStore.setState({
      isTranslating: true,
      translatedCount: 0,
      paragraphIds: [],
    });

    await act(async () => {
      root.render(<TranslationView />);
    });

    const progress = container.querySelector('[role="progressbar"]');
    expect(progress).not.toHaveAttribute('aria-valuenow');
    expect(progress).not.toHaveAttribute('aria-valuemax');
  });

  it('keeps a polite stopping announcement until the stop command clears translation state', async () => {
    let resolveStop!: () => void;
    const stopPromise = new Promise<void>((resolve) => {
      resolveStop = resolve;
    });
    invokeMock.mockImplementation(async (command: string) => {
      if (command === 'get_settings') return getSettingsResponse;
      if (command === 'stop_translation') {
        await stopPromise;
        return null;
      }
      return null;
    });
    useTranslationStore.setState({ isTranslating: true });

    await act(async () => {
      root.render(<TranslationView />);
    });

    const stopButton = Array.from(container.querySelectorAll('button')).find((button) =>
      button.textContent?.includes('번역 중지'),
    ) as HTMLButtonElement;
    expect(stopButton).toBeTruthy();

    await act(async () => {
      stopButton.dispatchEvent(new MouseEvent('click', { bubbles: true }));
      await Promise.resolve();
    });
    expect(stopButton).toHaveAttribute('aria-busy', 'true');
    expect(stopButton).toBeDisabled();
    expect(container.querySelector('[role="status"]')?.textContent).toContain('중지');

    await act(async () => {
      resolveStop();
      await stopPromise;
      useTranslationStore.setState({ isTranslating: false });
      await Promise.resolve();
    });

    expect(container.querySelector('[role="status"]')).toBeNull();
  });

  it('leaves terminal success and failure announcements to exactly one global toast', async () => {
    useTranslationStore.setState({ isTranslating: false });
    useUIStore.setState({
      toast: { message: '번역 완료', type: 'success' },
    });

    await act(async () => {
      root.render(
        <>
          <TranslationView />
          <Toast />
        </>,
      );
    });

    expect(document.body.querySelectorAll('[role="status"]')).toHaveLength(1);
    expect(document.body.querySelector('[role="status"]')?.textContent).toContain('번역 완료');

    act(() => {
      useUIStore.setState({
        toast: { message: '번역 실패', detail: '제공자 오류', type: 'error' },
      });
    });

    expect(document.body.querySelectorAll('[role="alert"]')).toHaveLength(1);
    expect(document.body.querySelectorAll('[role="status"]')).toHaveLength(0);
    expect(document.body.querySelector('[role="alert"]')?.textContent).toContain('제공자 오류');
  });
  it('offers LLM settings recovery when configuration is missing', async () => {
    getSettingsResponse = [];

    await act(async () => {
      root.render(<TranslationView />);
      await flushAsync();
    });

    const status = container.querySelector('#translation-llm-config-status');
    const recoveryButton = Array.from(container.querySelectorAll('button')).find(
      (button) => button.textContent === messages.translation.llmConfig.openSettings,
    );

    expect(status).toHaveAttribute('role', 'status');
    expect(status).toHaveAttribute('aria-live', 'polite');
    expect(status?.textContent).toContain(messages.translation.llmConfig.requiredDescription);
    expect(recoveryButton).toBeTruthy();
    expect(urlInputProps).toMatchObject({
      translationEnabled: false,
      submissionBlockedReasonId: 'translation-llm-config-status',
    });

    await act(async () => {
      (recoveryButton as HTMLButtonElement).click();
    });
    expect(useUIStore.getState().currentTab).toBe('settings');

    getSettingsResponse = baseSettings;
    await act(async () => {
      window.dispatchEvent(new Event('settings-changed'));
      await flushAsync();
    });

    expect(container.querySelector('#translation-llm-config-status')).toBeNull();
    expect(urlInputProps).toMatchObject({ translationEnabled: true });
  });

  it('blocks translation while settings changes are being rechecked', async () => {
    const pendingSettings = createDeferred<{ key: string; value: string }[]>();
    let settingsRequestCount = 0;
    invokeMock.mockImplementation((command: string) => {
      if (command !== 'get_settings') {
        return Promise.resolve(null);
      }

      settingsRequestCount += 1;
      return settingsRequestCount <= 2 ? Promise.resolve(baseSettings) : pendingSettings.promise;
    });

    await act(async () => {
      root.render(<TranslationView />);
      await flushAsync();
    });
    expect(settingsRequestCount).toBe(2);
    expect(urlInputProps).toMatchObject({ translationEnabled: true });

    await act(async () => {
      window.dispatchEvent(new Event('settings-changed'));
      await flushAsync();
    });
    expect(settingsRequestCount).toBe(3);
    expect(urlInputProps).toMatchObject({
      translationEnabled: false,
      submissionBlockedReasonId: 'translation-llm-config-status',
    });
    expect(container.querySelector('#translation-llm-config-status')?.textContent).toContain(
      messages.translation.llmConfig.checking,
    );

    await act(async () => {
      pendingSettings.resolve([]);
      await pendingSettings.promise;
      await flushAsync();
    });
    expect(urlInputProps).toMatchObject({ translationEnabled: false });
    expect(container.querySelector('#translation-llm-config-status')?.textContent).toContain(
      messages.translation.llmConfig.requiredDescription,
    );
  });
  it('keeps a newer valid settings result after an older missing result resolves', async () => {
    const firstSettingsRequest = createDeferred<{ key: string; value: string }[]>();
    const secondSettingsRequest = createDeferred<{ key: string; value: string }[]>();
    let settingsRequestCount = 0;
    invokeMock.mockImplementation((command: string) => {
      if (command !== 'get_settings') {
        return Promise.resolve(null);
      }

      settingsRequestCount += 1;
      if (settingsRequestCount === 1) {
        return Promise.resolve(baseSettings);
      }

      return settingsRequestCount === 2 ? firstSettingsRequest.promise : secondSettingsRequest.promise;
    });

    await act(async () => {
      root.render(<TranslationView />);
      await flushAsync();
    });
    expect(settingsRequestCount).toBe(2);
    expect(urlInputProps?.translationEnabled).toBe(false);

    await act(async () => {
      window.dispatchEvent(new Event('settings-changed'));
      await flushAsync();
    });
    expect(settingsRequestCount).toBe(3);

    await act(async () => {
      secondSettingsRequest.resolve(baseSettings);
      await secondSettingsRequest.promise;
      await flushAsync();
    });
    expect(container.querySelector('#translation-llm-config-status')).toBeNull();
    expect(urlInputProps).toMatchObject({ translationEnabled: true });

    await act(async () => {
      firstSettingsRequest.resolve([]);
      await firstSettingsRequest.promise;
      await flushAsync();
    });
    expect(container.querySelector('#translation-llm-config-status')).toBeNull();
    expect(urlInputProps).toMatchObject({ translationEnabled: true });
  });
});
