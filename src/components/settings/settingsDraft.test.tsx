import { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { invoke } from '@tauri-apps/api/core';
import { messages } from '../../i18n';
import { useAutosaveStore } from '../../stores/autosaveStore';
import { useUIStore } from '../../stores/uiStore';
import { translationDraft, viewDraft } from './settingsDraft';
import { TranslationSettings } from './TranslationSettings';
import { ViewSettings } from './ViewSettings';

vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn() }));
vi.mock('@tauri-apps/plugin-dialog', () => ({ ask: vi.fn() }));

describe('autosave of the translation and view settings', () => {
  const invokeMock = vi.mocked(invoke);
  let container: HTMLDivElement;
  let root: Root;
  let stored: Record<string, string>;
  let failing: Set<string>;
  let gate: Promise<void> | null;
  let consoleErrorSpy: ReturnType<typeof vi.spyOn>;

  beforeEach(() => {
    vi.useFakeTimers();
    consoleErrorSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
    container = document.createElement('div');
    document.body.appendChild(container);
    useUIStore.setState({ theme: 'dark', language: 'ko', toast: null, viewConfigVersion: 0 });
    stored = { reset_revision: '1', system_prompt: 'stored prompt', translation_note: 'stored note' };
    failing = new Set();
    gate = null;
    invokeMock.mockImplementation(async (command: string, args?: unknown) => {
      if (command === 'get_settings') return Object.entries(stored).map(([key, value]) => ({ key, value }));
      if (command !== 'set_setting') return undefined;
      const { key, value } = args as { key: string; value: string };
      await gate;
      if (failing.has(key)) throw new Error('disk full');
      stored[key] = value;
      return undefined;
    });
  });

  afterEach(async () => {
    await act(async () => root.unmount());
    await advance(0);
    container.remove();
    translationDraft.discard();
    viewDraft.discard();
    consoleErrorSpy.mockRestore();
    vi.clearAllMocks();
    vi.useRealTimers();
  });

  const advance = async (ms: number) => {
    await act(async () => {
      await vi.advanceTimersByTimeAsync(ms);
    });
  };
  const open = async (screen = <TranslationSettings />) => {
    root = createRoot(container);
    await act(async () => root.render(screen));
    await advance(0);
  };
  const reopen = async (screen?: React.JSX.Element) => {
    await act(async () => root.unmount());
    await advance(0);
    await open(screen);
  };
  const [PROMPT, NOTE] = [0, 1];
  const field = (index: number) => container.querySelectorAll('textarea')[index];
  const type = async (index: number, value: string) => {
    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value')!.set!.call(field(index), value);
      field(index).dispatchEvent(new Event('input', { bubbles: true }));
    });
  };
  const status = () => container.querySelector('[data-autosave]')!.getAttribute('data-autosave');
  const saves = () => invokeMock.mock.calls
    .filter(([command]) => command === 'set_setting')
    .map(([, args]) => args as { key: string; value: string; resetRevision?: string });
  const saveAgainButton = () => Array.from(container.querySelectorAll('button'))
    .find((button) => button.textContent === messages.settings.autosave.retry);
  const saveAgain = async () => {
    await act(async () => saveAgainButton()!.click());
    await advance(0);
  };

  it('writes nothing until the user edits, and then only the edited setting', async () => {
    await open();
    await advance(1_000);
    expect(saves()).toEqual([]);
    expect(status()).toBe('idle');

    await type(PROMPT, 'edited');
    await advance(500);
    expect(saves()).toEqual([{ key: 'system_prompt', value: 'edited', resetRevision: '1' }]);
  });

  it('shows saved only after the write succeeded', async () => {
    let finish!: () => void;
    gate = new Promise((resolve) => { finish = resolve; });
    await open();
    await type(PROMPT, 'edited');
    expect(status()).toBe('dirty');
    await advance(500);
    expect(status()).toBe('saving');
    finish();
    await advance(0);
    expect(status()).toBe('saved');
  });

  it('shows a failed write, keeps the edit and writes it again on request', async () => {
    failing.add('system_prompt');
    await open();
    await type(PROMPT, 'edited');
    await type(NOTE, 'edited note');
    await advance(500);

    expect(status()).toBe('failed');
    expect(useUIStore.getState().toast).toEqual({
      type: 'error', message: messages.settings.autosave.failedToast, detail: 'disk full',
    });
    expect(stored.translation_note).toBe('edited note');

    // A second failure keeps it too.
    await saveAgain();
    expect(status()).toBe('failed');

    failing.clear();
    const before = saves().length;
    await saveAgain();
    expect(status()).toBe('saved');
    expect(saveAgainButton()).toBeUndefined();
    expect(stored.system_prompt).toBe('edited');
    // Only the setting that is not stored yet.
    expect(saves().slice(before).map(({ key }) => key)).toEqual(['system_prompt']);
  });

  it('keeps an edit that failed while the screen closed, and shows it when the screen reopens', async () => {
    failing.add('system_prompt');
    await open();
    await type(PROMPT, 'edited');
    await reopen();

    expect(field(PROMPT).value).toBe('edited');
    expect(status()).toBe('failed');
    failing.clear();
    await saveAgain();
    expect(stored.system_prompt).toBe('edited');
  });

  it('shows an edit whose save ends while the reopened screen loads the older value', async () => {
    let finish!: () => void;
    gate = new Promise((resolve) => { finish = resolve; });
    await open();
    await type(PROMPT, 'edited');
    await act(async () => root.unmount());

    const older = Object.entries(stored).map(([key, value]) => ({ key, value }));
    let finishLoad!: () => void;
    invokeMock.mockImplementationOnce(() => new Promise((resolve) => { finishLoad = () => resolve(older); }));
    await open();
    finish();
    await advance(0);
    finishLoad();
    await advance(0);

    expect(stored.system_prompt).toBe('edited');
    expect(field(PROMPT).value).toBe('edited');
  });

  it('saves an edit made while a save runs', async () => {
    let finish!: () => void;
    gate = new Promise((resolve) => { finish = resolve; });
    await open();
    await type(PROMPT, 'first');
    await advance(500);
    await type(PROMPT, 'second');
    await advance(500);
    expect(saves()).toHaveLength(1);
    finish();
    await advance(0);

    expect(saves().map(({ value }) => value)).toEqual(['first', 'second']);
    expect(stored.system_prompt).toBe('second');
    expect(status()).toBe('saved');
  });

  it('drops an unsaved edit after Reset All in another window', async () => {
    failing.add('system_prompt');
    await open();
    await type(PROMPT, 'edited');
    await advance(500);
    stored = { reset_revision: '2' };
    failing.clear();
    await reopen();
    await advance(1_000);

    expect(field(PROMPT).value).toBe('');
    expect(status()).toBe('idle');
    expect(stored).toEqual({ reset_revision: '2' });
  });

  /** Opens a screen whose load ends only when the returned function runs. */
  const openLoading = async (screen?: React.JSX.Element) => {
    let end!: (error?: Error) => void;
    invokeMock.mockImplementationOnce(() => new Promise((resolve, reject) => {
      end = (error) => error
        ? reject(error)
        : resolve(Object.entries(stored).map(([key, value]) => ({ key, value })));
    }));
    await open(screen);
    return async (error?: Error) => {
      await act(async () => end(error));
      await advance(500);
    };
  };

  const controls = () => Array.from(container.querySelectorAll('fieldset :is(input, textarea, button)'));
  const locked = () => controls().map((control) => control.matches(':disabled'));
  const loadAgainButton = () => Array.from(container.querySelectorAll('button'))
    .find((button) => button.textContent === messages.settings.load.retry);
  const screens = [
    { name: 'translation', screen: <TranslationSettings />, failed: messages.settings.load.translationFailed },
    { name: 'view', screen: <ViewSettings />, failed: messages.settings.load.viewFailed },
  ];

  it.each(screens)('locks every $name control until the load ends', async ({ screen }) => {
    const finishLoad = await openLoading(screen);
    expect(locked().length).toBeGreaterThan(5);
    expect(locked()).not.toContain(false);
    await act(async () => container.querySelector<HTMLButtonElement>('[role="switch"]')!.click());
    await finishLoad();

    expect(container.querySelector('fieldset')!.disabled).toBe(false);
    expect(container.querySelector('[role="switch"]')!.getAttribute('aria-checked')).toBe('true');
    expect(saves()).toEqual([]);
  });

  it.each(screens)('keeps the $name controls locked after a failed load until a retry succeeds', async ({ screen, failed }) => {
    const finishLoad = await openLoading(screen);
    await finishLoad(new Error('db locked'));
    expect(locked()).not.toContain(false);
    expect(container.querySelector('[role="alert"]')!.textContent).toContain(failed);
    expect(container.querySelector('[role="alert"]')!.textContent).toContain('db locked');

    // A second failure keeps the retry.
    invokeMock.mockRejectedValueOnce('still locked');
    await act(async () => loadAgainButton()!.click());
    await advance(0);
    expect(container.querySelector('[role="alert"]')!.textContent).toContain('still locked');
    expect(locked()).not.toContain(false);

    await act(async () => loadAgainButton()!.click());
    await advance(0);
    expect(container.querySelector('[role="alert"]')).toBeNull();
    expect(container.querySelector('fieldset')!.disabled).toBe(false);
    await act(async () => container.querySelector<HTMLButtonElement>('[role="switch"]')!.click());
    await advance(500);
    expect(saves()).toHaveLength(1);
    expect(saves()[0].resetRevision).toBe('1');
    expect(status()).toBe('saved');
  });

  it('shows the stored values with the unsaved edit after a load retry', async () => {
    failing.add('system_prompt');
    await open();
    await type(PROMPT, 'edited');
    await act(async () => root.unmount());
    await advance(0);
    const finishLoad = await openLoading();
    await finishLoad(new Error('db locked'));
    await act(async () => loadAgainButton()!.click());
    await advance(0);

    expect(field(PROMPT).value).toBe('edited');
    expect(field(NOTE).value).toBe('stored note');
    expect(status()).toBe('failed');
  });

  it('opens the view settings with defaults when the stored view is not readable', async () => {
    stored.view_config = '{broken';
    await open(<ViewSettings />);
    expect(container.querySelector('fieldset')!.disabled).toBe(false);
    await act(async () => container.querySelector<HTMLButtonElement>('[role="switch"]')!.click());
    await advance(300);
    expect(JSON.parse(stored.view_config)).toMatchObject({ fontFamily: 'Pretendard', showOriginal: false });
  });

  it.each(['fulfilled', 'rejected'])(
    'ignores a %s save of edits that a Reset All in another window dropped',
    async (outcome) => {
      let finish!: () => void;
      gate = new Promise((resolve) => { finish = resolve; });
      if (outcome === 'rejected') failing.add('system_prompt');
      await open();
      await type(PROMPT, 'edited');
      await advance(500);
      stored = { reset_revision: '2' };
      await reopen();
      await type(PROMPT, 'edited');
      finish();
      await advance(0);

      expect(status()).toBe('dirty');
      expect(useUIStore.getState().toast).toBeNull();
      failing.clear();
      await advance(500);
      expect(saves().map(({ resetRevision }) => resetRevision)).toEqual(['1', '2']);
      expect(status()).toBe('saved');
    },
  );

  it('ignores a load of the closed screen that ends after the load of the reopened one', async () => {
    const older = Object.entries(stored).map(([key, value]) => ({ key, value }));
    let finishOldLoad!: () => void;
    invokeMock.mockImplementationOnce(() => new Promise((resolve) => { finishOldLoad = () => resolve(older); }));
    await open();
    await act(async () => root.unmount());
    stored = { reset_revision: '2' };
    await open();
    await type(PROMPT, 'edited');
    await act(async () => finishOldLoad());
    await advance(500);

    expect(saves()).toEqual([{ key: 'system_prompt', value: 'edited', resetRevision: '2' }]);
    expect(status()).toBe('saved');
  });

  it('retries a failed view save and refreshes the reader only after it is stored', async () => {
    const version = () => useUIStore.getState().viewConfigVersion;
    failing.add('view_config');
    await open(<ViewSettings />);
    await act(async () => container.querySelector<HTMLButtonElement>('[role="switch"]')!.click());
    await advance(300);
    expect(status()).toBe('failed');
    expect(version()).toBe(0);

    await reopen(<ViewSettings />);
    expect(container.querySelector('[role="switch"]')!.getAttribute('aria-checked')).toBe('false');
    failing.clear();
    await saveAgain();
    expect(JSON.parse(stored.view_config)).toMatchObject({ showOriginal: false });
    expect(version()).toBe(1);
    expect(useAutosaveStore.getState().status.view).toBe('saved');
  });
});
