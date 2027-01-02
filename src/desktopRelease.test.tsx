import { act } from 'react';
import { createRoot } from 'react-dom/client';
import { expect, it, vi } from 'vitest';
import { invoke } from '@tauri-apps/api/core';
import App from './App';
import { messages } from './i18n';
import { useSeriesStore } from './stores/seriesStore';
import { useTranslationStore } from './stores/translationStore';

vi.mock('@tauri-apps/api/app', () => ({ getVersion: async () => 'test' }));
vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn() }));
vi.mock('@tauri-apps/plugin-dialog', () => ({ ask: vi.fn(), message: vi.fn() }));
vi.mock('@tauri-apps/api/event', () => ({
  listen: async (name: string, handler: (event: { payload: unknown }) => void) => {
    const listener = (event: Event) => handler({ payload: (event as CustomEvent).detail });
    document.addEventListener(name, listener);
    return () => document.removeEventListener(name, listener);
  },
}));

const emit = (name: string, detail: unknown) => document.dispatchEvent(new CustomEvent(name, { detail }));
const chunk = (paragraph_id: string, text: string) =>
  emit('translation-chunk', { paragraph_id, text, is_complete: true });

it('recovers desktop settings and prefetches once after the reader retries the missing paragraph', async () => {
  vi.stubGlobal('ResizeObserver', class {
    observe() {}
    unobserve() {}
    disconnect() {}
  });
  const container = document.body.appendChild(document.createElement('div'));
  const root = createRoot(container);
  const stored: Record<string, string> = {
    reset_revision: '7',
    system_prompt: 'saved prompt',
    translation_note: 'first note',
    auto_proper_noun_dictionary_enabled: 'false',
    prefetch_next_chapter_enabled: 'false',
    llm_providers: JSON.stringify([{ id: 'alpha', type: 'gemini', name: 'Alpha', apiKeyConfigured: true }]),
    llm_models: JSON.stringify([{ id: 'm', name: 'Test model', modelId: 'test', providerId: 'alpha' }]),
    active_model_id: 'm',
  };
  const chapter = {
    site: 'syosetu', novel_id: 'n1234', novel_title: '테스트', chapter_number: 1,
    content_hash: 'revision-1', title: '第一話', subtitle: '', paragraphs: ['一', '二'],
    prev_url: null, next_url: 'https://example.invalid/2/',
  };
  let failRead = false;
  let failWrite = true;
  let completed: number[] = [];
  let finishPrefetch!: () => void;
  const prefetch = new Promise<void>((resolve) => { finishPrefetch = resolve; });
  const ipc = vi.mocked(invoke);
  const calls = (name: string) => ipc.mock.calls.filter(([cmd]) => cmd === name).map(([, args]) => args);
  const unexpected: string[] = [];
  ipc.mockImplementation(async (command, args) => {
    switch (command) {
      case 'get_settings':
        if (failRead) throw new Error('database is locked');
        return Object.entries(stored).map(([key, value]) => ({ key, value }));
      case 'set_setting': {
        const { key, value } = args as { key: string; value: string };
        if (failWrite) throw new Error('write blocked');
        stored[key] = value;
        return;
      }
      case 'parse_chapter': return chapter;
      case 'get_chapter_list':
        return { chapters: [1, 2].map(number => ({
          number, title: String(number), url: `https://example.invalid/${number}/`, status: 'pending',
        })) };
      case 'translate_paragraphs_streaming': {
        // Desktop listeners see the terminal event before the command resolves.
        const retry = calls(command).length === 2;
        if (retry) {
          completed = [1];
          chunk('p-2', '둘');
        } else {
          chunk('title', '제1화');
          chunk('p-1', '하나');
          emit('translation-failed-paragraphs', { failed_indices: [2], total: 3 });
        }
        emit('translation-complete', {
          success: retry, stopped: false, failed_count: retry ? 0 : 1,
          total: retry ? 1 : 3, input_tokens: 0, output_tokens: 0,
        });
        return { success: retry, translated: retry ? ['둘'] : ['제1화', '하나', ''] };
      }
      case 'get_completed_chapters': return completed;
      case 'prefetch_chapter_translation':
        await prefetch;
        completed = [1, 2];
        return true;
      case 'list_watchlist_items':
      case 'refresh_watchlist':
      case 'get_api_logs': return [];
      case 'get_api_logs_count': return 0;
      case 'get_cache_stats_detailed':
      case 'web_server_status':
      case 'check_for_update':
      case 'mark_episode_viewed': return null;
      default:
        unexpected.push(command);
        throw new Error(`Unexpected IPC: ${command}`);
    }
  });

  const find = (selector: string) => container.querySelector<HTMLElement>(selector)!;
  const click = async (selector: string) => act(async () => find(selector).click());
  const button = (panel: string, label: string) =>
    Array.from(find(panel).querySelectorAll('button')).find(element => element.textContent === label);
  const llm = '#settings-panel-llm';
  const translation = '#settings-panel-translation';
  const reader = '#panel-translation';
  const statuses = () => useSeriesStore.getState().chapterList.map(item => item.status);
  const retry = () => button(reader, messages.translation.translation.retry);
  const report = console.error;
  const errors = vi.spyOn(console, 'error').mockImplementation((message, ...details) => {
    if (message !== 'Failed to save settings:' && message !== 'Failed to load settings:') {
      report(message, ...details);
    }
  });
  try {
    useTranslationStore.setState({ currentUrl: 'https://example.invalid/1/' });
    await act(async () => root.render(<App />));
    await click('#tab-settings');
    await click('#settings-tab-translation');
    const prompt = find(`${translation} textarea`);
    expect(prompt).toHaveValue('saved prompt');
    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value')!.set!.call(prompt, 'my draft');
      prompt.dispatchEvent(new Event('input', { bubbles: true }));
    });
    await click('#tab-translation');
    expect(stored.system_prompt).toBe('saved prompt');
    expect(calls('set_setting')).toEqual([{ key: 'system_prompt', value: 'my draft', resetRevision: '7' }]);

    failRead = true;
    await click('#tab-settings');
    expect(find(`${translation} fieldset`)).toBeDisabled();
    expect(find(`${translation} [role="alert"]`)).toHaveTextContent('database is locked');
    await click('#settings-tab-llm');
    expect(button(llm, messages.settings.llm.providers.add)).toBeDisabled();
    expect(calls('set_setting')).toHaveLength(1);
    expect(calls('save_llm_settings')).toHaveLength(0);

    failRead = false;
    stored.translation_note = 'other instance';
    stored.llm_providers = JSON.stringify([
      { id: 'alpha', type: 'gemini', name: 'Alpha', apiKeyConfigured: true },
      { id: 'beta', type: 'gemini', name: 'Beta', apiKeyConfigured: true },
    ]);
    await click(`${llm} [role="alert"] button`);
    expect(find(llm)).toHaveTextContent('Beta');
    expect(button(llm, messages.settings.llm.providers.add)).toBeEnabled();
    await click('#settings-tab-translation');
    await click(`${translation} [role="alert"] button`);
    expect(find(`${translation} fieldset`)).toBeEnabled();
    expect(find(`${translation} textarea`)).toHaveValue('my draft');
    expect(find(translation).querySelectorAll('textarea')[1]).toHaveValue('other instance');
    expect(find(`${translation} [data-autosave]`)).toHaveAttribute('data-autosave', 'failed');
    failWrite = false;
    await act(async () => button(translation, messages.settings.autosave.retry)!.click());
    expect(stored.system_prompt).toBe('my draft');
    expect(find(`${translation} [data-autosave]`)).toHaveAttribute('data-autosave', 'saved');
    await act(async () => find(translation).querySelectorAll<HTMLButtonElement>('[role="switch"]')[1].click());
    expect(calls('set_setting').slice(1)).toEqual([
      { key: 'system_prompt', value: 'my draft', resetRevision: '7' },
      { key: 'prefetch_next_chapter_enabled', value: 'true', resetRevision: '7' },
    ]);

    await click('#tab-translation');
    await click(`${reader} button[type="submit"]`);
    expect(retry()).toBeEnabled();
    expect(find(reader)).toHaveTextContent('하나');
    expect(statuses()).toEqual(['pending', 'pending']);
    expect(calls('prefetch_chapter_translation')).toEqual([]);
    await act(async () => retry()!.click());
    expect(calls('translate_paragraphs_streaming')).toEqual([
      { request: expect.objectContaining({ paragraphs: ['第一話', '一', '二'] }) },
      { request: expect.objectContaining({ paragraphs: ['二'], originalIndices: [2], contentHash: 'revision-1' }) },
    ]);
    expect(retry()).toBeUndefined();
    expect(find(reader)).toHaveTextContent('둘');
    expect(statuses()).toEqual(['completed', 'pending']);
    expect(calls('prefetch_chapter_translation')).toEqual([{
      url: chapter.next_url, after: { site: 'syosetu', novelId: 'n1234', chapterNumber: 1 },
    }]);
    await act(async () => finishPrefetch());
    expect(statuses()).toEqual(['completed', 'completed']);
    expect(calls('prefetch_chapter_translation')).toHaveLength(1);
    expect(unexpected).toEqual([]);
  } finally {
    await act(async () => root.unmount());
    container.remove();
    errors.mockRestore();
    vi.unstubAllGlobals();
  }
});
