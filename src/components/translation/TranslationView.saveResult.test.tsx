import { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { message } from '@tauri-apps/plugin-dialog';
import { TranslationView } from './TranslationView';
import { getMessages } from '../../i18n';
import { useSeriesStore } from '../../stores/seriesStore';
import { useTranslationStore } from '../../stores/translationStore';
import { useUIStore } from '../../stores/uiStore';

const { invokeMock, platform, saveResults } = vi.hoisted(() => ({
  invokeMock: vi.fn(),
  platform: { isWeb: false },
  saveResults: [] as unknown[],
}));

vi.mock('../../platform/runtime', () => ({
  get isWeb() {
    return platform.isWeb;
  },
}));
vi.mock('../../platform/client', () => ({ invoke: invokeMock, listen: vi.fn(async () => () => {}) }));
vi.mock('@tauri-apps/plugin-dialog', () => ({ message: vi.fn(async () => 'Ok') }));
vi.mock('./UrlInput', () => ({ UrlInput: () => null }));
vi.mock('./ParagraphList', () => ({ ParagraphList: () => null }));
vi.mock('./CharacterDictionaryModal', () => ({ CharacterDictionaryModal: () => null }));
vi.mock('../common/DebugPanel', () => ({ DebugPanel: () => null }));
// The real modal, with the result of each save recorded.
vi.mock('./SaveModal', async (importOriginal) => {
  const { SaveModal } = await importOriginal<typeof import('./SaveModal')>();
  return {
    SaveModal: ({ onSave, ...props }: React.ComponentProps<typeof SaveModal>) => (
      <SaveModal
        {...props}
        onSave={async (format, includeOriginal) => {
          const result = await onSave(format, includeOriginal);
          saveResults.push(result);
          return result;
        }}
      />
    ),
  };
});

const ko = getMessages('ko');
const savedPath = '/synthetic/title.html';

const dialog = () => document.querySelector('[role="dialog"]');
const button = (label: string, scope: ParentNode = document) =>
  Array.from(scope.querySelectorAll('button')).find(
    (candidate) => candidate.textContent?.trim() === label || candidate.getAttribute('aria-label') === label,
  )!;

// Lets a wrongly closed dialog leave the document before a check that it is open.
const settle = () => act(async () => {
  await new Promise((resolve) => setTimeout(resolve, 50));
});

const dismissals: [string, () => void][] = [
  ['the title bar button', () => button('닫기').click()],
  ['Escape', () => {
    dialog()!.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }));
  }],
  ['the backdrop', () => {
    for (const type of ['pointerdown', 'mousedown', 'pointerup', 'mouseup', 'click']) {
      document.body.dispatchEvent(new MouseEvent(type, { bubbles: true }));
    }
  }],
  ['the cancel button', () => button(ko.translation.saveModal.cancel).click()],
];

describe('TranslationView save result', () => {
  let container: HTMLDivElement;
  let root: Root;
  let opener: HTMLButtonElement;
  let finishSave: (path: string) => void;
  let failSave: (error: unknown) => void;

  beforeEach(async () => {
    platform.isWeb = false;
    saveResults.length = 0;
    invokeMock.mockImplementation(async (command: string) => {
      if (command === 'get_settings') return [];
      if (command === 'save_chapter_with_dialog') {
        return new Promise((resolve, reject) => {
          finishSave = resolve;
          failSave = reject;
        });
      }
      return null;
    });
    useUIStore.setState({ theme: 'dark', language: 'ko', toast: null });
    useSeriesStore.setState({ batchProgress: null, watchlistItems: [] });
    useTranslationStore.setState({ isTranslating: false, pendingCharacterDictionaryReview: null });
    useTranslationStore.getState().setChapterContent({
      site: 'syosetu',
      novel_id: 'n0000aa',
      chapter_number: 1,
      content_hash: 'synthetic-hash',
      title: '原題',
      subtitle: '',
      paragraphs: [{ id: 'p-1', original: '原文', translated: '번역문', isSpacer: false }],
      prev_url: null,
      next_url: null,
      source_url: 'https://ncode.syosetu.com/n0000aa/1/',
    });

    container = document.createElement('div');
    document.body.appendChild(container);
    root = createRoot(container);
    await act(async () => {
      root.render(<TranslationView />);
    });
    opener = button(ko.common.actions.save, container);
    opener.focus();
    await act(async () => opener.click());
    await settle();
    await act(async () => {
      dialog()!.querySelector<HTMLInputElement>('input[value="html"]')!.click();
      dialog()!.querySelector<HTMLInputElement>('input[type="checkbox"]')!.click();
    });
  });

  afterEach(() => {
    act(() => root.unmount());
    container.remove();
    vi.clearAllMocks();
  });

  const startSave = () => act(async () => button(ko.translation.saveModal.save, dialog()!).click());

  const expectClosedWithFocusRestored = async () => {
    // Each settle is its own act, because React applies the updates when act ends.
    for (let i = 0; i < 40 && dialog(); i += 1) await settle();
    expect(dialog()).toBeNull();
    expect(document.activeElement).toBe(opener);
  };

  const expectOpenWithOptions = () => {
    expect(dialog()).not.toBeNull();
    expect(dialog()!.querySelector<HTMLInputElement>('input[value="html"]')).toBeChecked();
    expect(dialog()!.querySelector<HTMLInputElement>('input[type="checkbox"]')).toBeChecked();
    expect(button(ko.translation.saveModal.save, dialog()!)).toBeEnabled();
  };

  it('returns success and closes', async () => {
    await startSave();
    await act(async () => finishSave(savedPath));
    await settle();

    expect(saveResults).toEqual(['success']);
    expect(vi.mocked(message)).toHaveBeenCalledTimes(1);
    await expectClosedWithFocusRestored();
  });

  it('returns success when the file was written but the message dialog fails', async () => {
    vi.mocked(message).mockRejectedValueOnce(new Error('dialog unavailable'));
    await startSave();
    await act(async () => finishSave(savedPath));
    await settle();

    expect(saveResults).toEqual(['success']);
    expect(vi.mocked(message)).toHaveBeenCalledTimes(1);
    expect(useUIStore.getState().toast?.message).toBe(ko.translation.saveResult.successMessage(savedPath));
    await expectClosedWithFocusRestored();
  });

  it('returns cancelled and closes without a message when the native dialog is cancelled', async () => {
    await startSave();
    await act(async () => failSave('저장이 취소되었습니다.'));
    await settle();

    expect(saveResults).toEqual(['cancelled']);
    expect(vi.mocked(message)).not.toHaveBeenCalled();
    await expectClosedWithFocusRestored();
  });

  it.each([
    '파일 쓰기 실패: disk full',
    '파일 생성 실패: 사용자가 작업을 취소했습니다. (os error 1223)',
  ])('returns failed and keeps the options for "%s"', async (error) => {
    await startSave();
    await act(async () => failSave(error));
    await settle();

    expect(saveResults).toEqual(['failed']);
    expect(vi.mocked(message)).toHaveBeenCalledWith(
      ko.translation.saveResult.failureMessage(error),
      { title: ko.translation.saveResult.failureTitle, kind: 'error' },
    );
    expectOpenWithOptions();

    await startSave();
    expect(invokeMock).toHaveBeenLastCalledWith('save_chapter_with_dialog', {
      request: expect.objectContaining({ format: 'html', include_original: true }),
    });
    await act(async () => finishSave(savedPath));

    await expectClosedWithFocusRestored();
  });

  it('closes after a web download', async () => {
    platform.isWeb = true;
    await startSave();
    await act(async () => finishSave('title.html'));
    await settle();

    expect(saveResults).toEqual(['success']);
    expect(useUIStore.getState().toast?.message).toBe(ko.common.web.download);
    expect(vi.mocked(message)).not.toHaveBeenCalled();
    await expectClosedWithFocusRestored();
  });

  it('stays open after a failed web download', async () => {
    platform.isWeb = true;
    await startSave();
    await act(async () => failSave(new Error('offline')));
    await settle();

    expect(saveResults).toEqual(['failed']);
    expect(useUIStore.getState().toast?.type).toBe('error');
    expect(vi.mocked(message)).not.toHaveBeenCalled();
    expectOpenWithOptions();
  });

  it.each(dismissals)('closes through %s when no save is active', async (_, dismiss) => {
    await act(async () => dismiss());

    await expectClosedWithFocusRestored();
  });

  it.each(dismissals)('stays open through %s during a save', async (_, dismiss) => {
    await startSave();
    await act(async () => dismiss());
    await settle();

    expect(dialog()).not.toBeNull();

    await act(async () => failSave('파일 쓰기 실패: disk full'));
    await settle();
    expectOpenWithOptions();

    await act(async () => dismiss());
    await expectClosedWithFocusRestored();
  });
});
