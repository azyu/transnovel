import { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { message } from '@tauri-apps/plugin-dialog';
import { TranslationView } from './TranslationView';
import { getMessages } from '../../i18n';
import { useUIStore } from '../../stores/uiStore';
import { useTranslationStore } from '../../stores/translationStore';

const settings = [
  { key: 'active_model_id', value: 'model-1' },
  { key: 'llm_models', value: JSON.stringify([{ id: 'model-1', providerId: 'provider-1' }]) },
  { key: 'llm_providers', value: JSON.stringify([{ id: 'provider-1' }]) },
];

let saveResult: () => Promise<string> = async () => '/synthetic/번역 제목.html';
const invokeMock = vi.fn<(command: string, args?: unknown) => Promise<unknown>>(async (command) => {
  if (command === 'get_settings') return settings;
  if (command === 'save_chapter_with_dialog') return saveResult();
  return null;
});

vi.mock('@tauri-apps/api/core', () => ({
  invoke: (command: string, args?: unknown) => invokeMock(command, args),
}));

vi.mock('@tauri-apps/plugin-dialog', () => ({
  message: vi.fn(async () => 'Ok'),
}));

vi.mock('./UrlInput', () => ({ UrlInput: () => null }));
vi.mock('./ParagraphList', () => ({ ParagraphList: () => null }));
vi.mock('./CharacterDictionaryModal', () => ({ CharacterDictionaryModal: () => null }));
vi.mock('../common/DebugPanel', () => ({ DebugPanel: () => null }));
vi.mock('../../hooks/useWatchlist', () => ({
  useWatchlist: () => ({ addWatchlistItem: vi.fn(async () => {}) }),
}));
vi.mock('../../hooks/useTranslation', () => ({
  useTranslation: () => ({
    parseAndTranslate: vi.fn(async () => {}),
    retryFailedParagraphs: vi.fn(async () => {}),
    getCharacterDictionary: vi.fn(async () => ({ entries: [], resetRevision: null })),
    saveCharacterDictionary: vi.fn(async () => {}),
  }),
  mergeCharacterDictionaryEntries: (entries: unknown[]) => entries,
  resolveCharacterDictionaryTarget: () => null,
}));

const ko = getMessages('ko');

const flush = async () => {
  for (let i = 0; i < 5; i += 1) await Promise.resolve();
};

const buttonByText = (scope: ParentNode, text: string) =>
  Array.from(scope.querySelectorAll('button')).find((button) => button.textContent?.trim() === text);

const saveCalls = () => invokeMock.mock.calls.filter(([command]) => command === 'save_chapter_with_dialog');

describe('TranslationView chapter save', () => {
  let container: HTMLDivElement;
  let root: Root;

  beforeEach(() => {
    container = document.createElement('div');
    document.body.appendChild(container);
    root = createRoot(container);
    saveResult = async () => '/synthetic/번역 제목.html';
    useUIStore.setState({ currentTab: 'translation', theme: 'dark', language: 'ko', toast: null });
    useTranslationStore.setState({
      currentUrl: 'https://ncode.syosetu.com/n0000aa/1/',
      chapter: {
        site: 'syosetu',
        novelId: 'n0000aa',
        novelTitle: '合成作品',
        chapterNumber: 1,
        contentHash: 'synthetic-hash',
        title: '原題',
        subtitle: '原副題',
        prevUrl: null,
        nextUrl: null,
        sourceUrl: 'https://ncode.syosetu.com/n0000aa/1/',
      },
      translatedTitle: '번역 제목',
      translatedSubtitle: '번역 부제',
      paragraphIds: ['p-1'],
      paragraphById: { 'p-1': { id: 'p-1', original: '原文', translated: '번역문' } },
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
    vi.clearAllMocks();
  });

  const saveAsHtmlWithOriginal = async () => {
    await act(async () => {
      root.render(<TranslationView />);
      await flush();
    });

    const openButton = buttonByText(container, ko.common.actions.save);
    expect(openButton).toBeEnabled();
    await act(async () => {
      openButton?.click();
      await flush();
    });

    const dialog = document.querySelector('[role="dialog"]');
    expect(dialog).toBeTruthy();
    const htmlOption = dialog?.querySelector<HTMLInputElement>('input[type="radio"][value="html"]');
    const includeOriginal = dialog?.querySelector<HTMLInputElement>('input[type="checkbox"]');
    await act(async () => {
      htmlOption?.click();
      includeOriginal?.click();
      await flush();
    });

    await act(async () => {
      buttonByText(dialog!, ko.translation.saveModal.save)?.click();
      await flush();
    });
  };

  it('sends the chapter through save_chapter_with_dialog and reports the saved path', async () => {
    await saveAsHtmlWithOriginal();

    expect(saveCalls()).toEqual([
      [
        'save_chapter_with_dialog',
        {
          request: {
            title: '번역 제목',
            subtitle: '번역 부제',
            paragraphs: [{ original: '原文', translated: '번역문' }],
            format: 'html',
            include_original: true,
          },
        },
      ],
    ]);
    expect(vi.mocked(message)).toHaveBeenCalledWith(
      ko.translation.saveResult.successMessage('/synthetic/번역 제목.html'),
      { title: ko.translation.saveResult.successTitle },
    );
  });

  it('stays silent when the user cancels the native save dialog', async () => {
    saveResult = async () => {
      throw '저장이 취소되었습니다.';
    };

    await saveAsHtmlWithOriginal();

    expect(saveCalls()).toHaveLength(1);
    expect(vi.mocked(message)).not.toHaveBeenCalled();
  });

  it('shows the backend error when saving fails', async () => {
    saveResult = async () => {
      throw '파일 생성 실패: synthetic';
    };

    await saveAsHtmlWithOriginal();

    expect(saveCalls()).toHaveLength(1);
    expect(vi.mocked(message)).toHaveBeenCalledWith(
      ko.translation.saveResult.failureMessage('파일 생성 실패: synthetic'),
      { title: ko.translation.saveResult.failureTitle, kind: 'error' },
    );
  });
});
