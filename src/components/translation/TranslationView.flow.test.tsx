import { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { TranslationView } from './TranslationView';
import { getMessages, messages } from '../../i18n';
import { useUIStore } from '../../stores/uiStore';
import { useSeriesStore } from '../../stores/seriesStore';
import { useTranslationStore } from '../../stores/translationStore';
import { useUpdateStore } from '../../stores/updateStore';

// The view with the real hook and the real dictionary dialog; only the backend is faked.
const { invokeMock, listenMock } = vi.hoisted(() => ({
  invokeMock: vi.fn(),
  listenMock: vi.fn(),
}));

vi.mock('@tauri-apps/api/core', () => ({ invoke: invokeMock }));
vi.mock('@tauri-apps/api/event', () => ({ listen: listenMock }));
vi.mock('@tauri-apps/plugin-dialog', () => ({ message: vi.fn(async () => {}) }));
vi.mock('./UrlInput', () => ({ UrlInput: () => null }));
vi.mock('./ParagraphList', () => ({ ParagraphList: () => null }));
vi.mock('./SaveModal', () => ({ SaveModal: () => null }));
vi.mock('../common/DebugPanel', () => ({ DebugPanel: () => null }));
vi.mock('../../hooks/useWatchlist', () => ({
  useWatchlist: () => ({ addWatchlistItem: vi.fn() }),
}));
vi.mock('../../hooks/useViewSettings', () => ({
  useViewSettings: () => ({ config: { displayLayout: 'stacked', showOriginal: true } }),
}));

type Listener = (event: { payload: unknown }) => void | Promise<void>;

const chapterUrl = 'https://ncode.syosetu.com/n1234/2/';
const nextUrl = 'https://ncode.syosetu.com/n1234/3/';

describe('TranslationView translation flow', () => {
  let container: HTMLDivElement;
  let root: Root;
  let listeners: Map<string, Listener>;
  let listenGate: Promise<void> | null;
  let finishSave: (outcome?: 'saved' | 'refused') => void;
  let resetRevision: string | null;
  let failSave: (error: Error) => void;

  const calls = (name: string) => invokeMock.mock.calls.filter(([command]) => command === name);

  const button = (label: string) =>
    Array.from(document.body.querySelectorAll('button')).find(
      (candidate) => candidate.textContent === label || candidate.getAttribute('aria-label') === label,
    )!;

  const click = async (label: string) => {
    await act(async () => {
      button(label).click();
    });
  };

  const emit = async (event: string, payload: unknown) => {
    await act(async () => {
      await listeners.get(event)?.({ payload });
    });
  };

  beforeEach(async () => {
    container = document.createElement('div');
    document.body.appendChild(container);
    // jsdom does not implement element scrolling.
    HTMLElement.prototype.scrollTo = vi.fn();
    root = createRoot(container);
    listeners = new Map();
    listenGate = null;
    resetRevision = null;
    listenMock.mockImplementation(async (event: string, handler: Listener) => {
      listeners.set(event, handler);
      if (listenGate) await listenGate;
      return vi.fn();
    });
    invokeMock.mockImplementation(async (command: string) => {
      if (command === 'parse_chapter') {
        return {
          site: 'syosetu',
          novel_id: 'n1234',
          chapter_number: 3,
          content_hash: 'hash-3',
          title: '第3話',
          subtitle: '',
          paragraphs: ['本文'],
          prev_url: chapterUrl,
          next_url: 'https://ncode.syosetu.com/n1234/4/',
          novel_title: '작품',
        };
      }
      if (command === 'get_chapter_list') return { chapters: [] };
      if (command === 'get_completed_chapters') return [3];
      if (command === 'get_settings') return [];
      if (command === 'get_novel_character_dictionary') return { entries: [], resetRevision };
      if (command === 'extract_character_dictionary_candidates') {
        return [{ source_text: '太郎', reading: 'たろう', target_name: '타로' }];
      }
      if (command === 'save_novel_character_dictionary') {
        return new Promise((resolve, reject) => {
          finishSave = (outcome = 'saved') => resolve(outcome);
          failSave = reject;
        });
      }
      if (command === 'prefetch_chapter_translation') return false;
      if (command === 'translate_paragraphs_streaming') {
        return { success: true, translated: ['제3화', '본문'] };
      }
      return null;
    });
    useUIStore.setState({ theme: 'dark', language: 'ko', toast: null });
    useUpdateStore.setState({ status: 'idle' });
    useSeriesStore.setState({ batchProgress: null, watchlistItems: [] });
    useTranslationStore.setState({ isTranslating: false, prefetchChoice: null });
    useTranslationStore.getState().setChapterContent({
      site: 'syosetu',
      novel_id: 'n1234',
      chapter_number: 2,
      content_hash: 'hash-2',
      title: '第2話',
      subtitle: '',
      paragraphs: [{ id: 'p-1', original: '本文', translated: '본문', isSpacer: false }],
      prev_url: null,
      next_url: nextUrl,
      source_url: chapterUrl,
    });
    await act(async () => {
      root.render(<TranslationView />);
    });
  });

  afterEach(() => {
    act(() => {
      root.unmount();
    });
    container.remove();
    document.body.innerHTML = '';
    vi.clearAllMocks();
  });

  it('does not send the request when Stop is pressed before it, and ends the background work', async () => {
    // A prefetch of this chapter can be running. The backend ends the background work
    // and then rejects the Stop, because the interactive job does not exist yet.
    const backend = invokeMock.getMockImplementation()!;
    invokeMock.mockImplementation(async (command: string) => {
      if (command === 'stop_translation') {
        throw new Error('번역을 시작한 창에서만 제어할 수 있습니다.');
      }
      return backend(command);
    });
    let release: () => void = () => {};
    listenGate = new Promise<void>((resolve) => {
      release = resolve;
    });
    await click(messages.translation.navigation.nextChapter);

    await click(messages.translation.translation.stop);
    await act(async () => {
      release();
    });

    expect(calls('stop_translation')).toHaveLength(1);
    expect(calls('translate_paragraphs_streaming')).toHaveLength(0);
    expect(calls('prefetch_chapter_translation')).toHaveLength(0);
    expect(useTranslationStore.getState().isTranslating).toBe(false);
    expect(useUIStore.getState().toast?.type).not.toBe('error');
  });

  const saveReview = async () => {
    await click(messages.translation.navigation.nextChapter);
    await emit('translation-chunk', { paragraph_id: 'p-1', text: '본문', is_complete: true });
    await emit('translation-complete', {
      success: true,
      total: 2,
      failed_count: 0,
      input_tokens: 0,
      output_tokens: 0,
    });
    await click(messages.translation.dictionary.reviewSaveLabel);
    expect(calls('save_novel_character_dictionary')).toHaveLength(1);
  };

  it.each([
    ['the title bar button', () => click('닫기')],
    ['Escape', async () => {
      await act(async () => {
        document.querySelector('[role="dialog"]')!.dispatchEvent(
          new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }),
        );
      });
    }],
    ['an outside click', async () => {
      await act(async () => {
        for (const type of ['pointerdown', 'mousedown', 'pointerup', 'mouseup', 'click']) {
          document.body.dispatchEvent(new MouseEvent(type, { bubbles: true }));
        }
      });
    }],
    ['the cancel button', () => click(messages.translation.dictionaryModal.actions.cancel)],
  ])('keeps the review pending when %s is used during its save', async (_, dismiss) => {
    await saveReview();

    await dismiss();

    expect(useTranslationStore.getState().pendingCharacterDictionaryReview).not.toBeNull();
    expect(calls('prefetch_chapter_translation')).toHaveLength(0);

    await act(async () => {
      finishSave();
    });

    expect(useTranslationStore.getState().pendingCharacterDictionaryReview).toBeNull();
    expect(calls('prefetch_chapter_translation')).toHaveLength(1);
  });

  it('keeps the review open after a failed save, and lets it be closed then', async () => {
    await saveReview();
    await click('닫기');

    await act(async () => {
      failSave(new Error('disk full'));
    });

    expect(document.querySelector('[role="dialog"]')).not.toBeNull();
    expect(useTranslationStore.getState().pendingCharacterDictionaryReview).not.toBeNull();
    expect(calls('prefetch_chapter_translation')).toHaveLength(0);

    await click('닫기');

    expect(calls('prefetch_chapter_translation')).toHaveLength(1);
  });

  it.each(['ko', 'en'] as const)('keeps the edits and explains the refusal in %s after a reset in another window', async (language) => {
    useUIStore.setState({ language });
    await act(async () => {});
    const { dictionary, dictionaryModal } = getMessages(language).translation;
    const targetName = () => document.body.querySelector<HTMLInputElement>(
      `input[placeholder="${dictionaryModal.fields.targetName.placeholder}"]`,
    )!;
    await click(dictionary.open);
    act(() => {
      const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!;
      setter.call(targetName(), '입력한 이름');
      targetName().dispatchEvent(new Event('input', { bubbles: true }));
    });
    await click(dictionary.manualSaveLabel);
    await act(async () => {
      finishSave('refused');
    });

    expect(targetName().value).toBe('입력한 이름');
    expect(useUIStore.getState().toast).toMatchObject({
      type: 'error',
      message: dictionary.saveFailed,
      detail: dictionary.saveRefused,
    });
  });

  it('saves a review with the revision of its own dictionary read, not of the read before the save', async () => {
    resetRevision = '100';
    await click(messages.translation.navigation.nextChapter);
    await emit('translation-complete', {
      success: true, total: 2, failed_count: 0, input_tokens: 0, output_tokens: 0,
    });
    // Another window resets the data while the review is open.
    resetRevision = '200';
    await click(messages.translation.dictionary.reviewSaveLabel);

    expect(calls('save_novel_character_dictionary')[0][1]).toMatchObject({ resetRevision: '100' });
    await act(async () => {
      finishSave('refused');
    });
    expect(useTranslationStore.getState().pendingCharacterDictionaryReview).not.toBeNull();
    expect(button(messages.translation.dictionary.reviewSaveLabel)).toBeEnabled();
  });
});
