import { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { ParagraphList } from './ParagraphList';
import { messages } from '../../i18n';
import { useDebugStore } from '../../stores/debugStore';
import { useUIStore } from '../../stores/uiStore';
import { useTranslationStore } from '../../stores/translationStore';

vi.mock('@tauri-apps/api/core', () => ({
  invoke: vi.fn(async () => []),
}));

describe('ParagraphList', () => {
  let container: HTMLDivElement;
  let root: Root;
  let originalParagraphListMessages: unknown;

  beforeEach(() => {
    container = document.createElement('div');
    document.body.appendChild(container);
    root = createRoot(container);
    originalParagraphListMessages = (messages.translation as { paragraphList?: unknown }).paragraphList;

    useUIStore.setState({ theme: 'dark', language: 'ko', viewConfigVersion: 0 });
    useDebugStore.setState({ debugMode: false });
    useTranslationStore.setState({
      paragraphIds: ['p-1'],
      paragraphById: {
        'p-1': {
          id: 'p-1',
          original: '원문',
          translated: '',
        },
      },
    });
  });

  afterEach(() => {
    act(() => {
      root.unmount();
    });
    container.remove();
    (messages.translation as { paragraphList?: unknown }).paragraphList = originalParagraphListMessages;
    vi.clearAllMocks();
  });

  it('renders parsed novel text literally, including HTML-like text', async () => {
    const original = '<img src="x" onerror="throw 1">原文';
    useTranslationStore.setState({ paragraphById: { 'p-1': { id: 'p-1', original, translated: '' } } });
    await act(async () => root.render(<ParagraphList />));
    expect(container.querySelector('img')).toBeNull();
    expect(container.textContent).toContain(original);
  });

  it('renders pending text from i18n messages', async () => {
    (messages.translation as { paragraphList?: unknown }).paragraphList = {
      pending: 'Paragraph pending sentinel',
    };

    await act(async () => {
      root.render(<ParagraphList />);
    });

    await act(async () => {
      await Promise.resolve();
    });

    expect(container.textContent).toContain('Paragraph pending sentinel');
  });

  it('renders whitespace-only translations as pending', async () => {
    useTranslationStore.setState({
      paragraphById: { 'p-1': { id: 'p-1', original: '원문', translated: ' \n ' } },
    });

    await act(async () => {
      root.render(<ParagraphList />);
    });

    expect(container.textContent).toContain(messages.translation.paragraphList.pending);
  });

  it('renders spacer paragraphs without pending text', async () => {
    (messages.translation as { paragraphList?: unknown }).paragraphList = {
      pending: 'Paragraph pending sentinel',
    };
    useTranslationStore.setState({
      paragraphIds: ['p-1'],
      paragraphById: {
        'p-1': {
          id: 'p-1',
          original: '',
          translated: '',
          isSpacer: true,
        },
      },
    });

    await act(async () => {
      root.render(<ParagraphList />);
    });

    await act(async () => {
      await Promise.resolve();
    });

    expect(container.textContent).not.toContain('Paragraph pending sentinel');
  });

  it('shows paragraph ids only in debug mode', async () => {
    await act(async () => {
      root.render(<ParagraphList />);
    });

    expect(container.textContent).not.toContain('p-1');

    await act(async () => {
      useDebugStore.setState({ debugMode: true });
    });

    expect(container.textContent).toContain('p-1');
  });
});
