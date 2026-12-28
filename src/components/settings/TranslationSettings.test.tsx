import { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { invoke } from '@tauri-apps/api/core';
import { TranslationSettings } from './TranslationSettings';
import { messages } from '../../i18n';
import { useUIStore } from '../../stores/uiStore';
import { useTranslationStore } from '../../stores/translationStore';

vi.mock('@tauri-apps/api/core', () => ({
  invoke: vi.fn(),
}));

vi.mock('@tauri-apps/plugin-dialog', () => ({
  ask: vi.fn(),
}));

describe('TranslationSettings', () => {
  const invokeMock = vi.mocked(invoke);
  let container: HTMLDivElement;
  let root: Root;
  let originalSettingsMessages: unknown;
  let consoleErrorSpy: ReturnType<typeof vi.spyOn>;

  beforeEach(() => {
    consoleErrorSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
    container = document.createElement('div');
    document.body.appendChild(container);
    root = createRoot(container);
    useUIStore.setState({ theme: 'dark' });
    originalSettingsMessages = messages.settings;
    invokeMock.mockResolvedValue([]);
  });

  afterEach(() => {
    act(() => {
      root.unmount();
    });
    container.remove();
    consoleErrorSpy.mockRestore();
    (messages as { settings: unknown }).settings = originalSettingsMessages;
    vi.clearAllMocks();
  });

  it('renders labels from settings i18n messages', async () => {
    const originalSettings = originalSettingsMessages as typeof messages.settings;
    (messages as { settings: unknown }).settings = {
      ...originalSettings,
      translation: {
        ...originalSettings.translation,
        title: 'Translation title sentinel',
        description: 'Translation description sentinel',
        systemPromptLabel: 'System prompt sentinel',
        resetPrompt: 'Reset prompt sentinel',
        autoProperNounToggleLabel: 'Proper noun toggle sentinel',
      },
    };

    await act(async () => {
      root.render(<TranslationSettings />);
    });

    await act(async () => {
      await Promise.resolve();
    });

    expect(container.textContent).toContain('Translation title sentinel');
    expect(container.textContent).toContain('Translation description sentinel');
    expect(container.textContent).toContain('System prompt sentinel');
    expect(container.textContent).toContain('Reset prompt sentinel');
    expect(container.textContent).toContain('Proper noun toggle sentinel');
  });

  it('renders the substitutions format hint in English when the UI language is English', async () => {
    useUIStore.setState({ theme: 'dark', language: 'en' });

    await act(async () => {
      root.render(<TranslationSettings />);
    });

    await act(async () => {
      await Promise.resolve();
    });

    expect(container.textContent).toContain(
      'Use one source/replacement pair per line. Regex is supported. source/replacement',
    );
    expect(container.textContent).not.toContain('원본/치환');
  });

  describe('next chapter prefetch toggle', () => {
    const key = 'prefetch_next_chapter_enabled';
    let finishSave: () => void;
    let pendingSaves: (() => void)[];

    const keySaves = () =>
      invokeMock.mock.calls.filter(
        ([command, args]) => command === 'set_setting' && (args as { key: string }).key === key,
      );

    const renderWithStoredValue = async (value: 'true' | 'false', others: { key: string; value: string }[] = []) => {
      invokeMock.mockImplementation((async (command: string, args?: { key: string }) => {
        if (command === 'get_settings') return [{ key, value }, ...others];
        if (command === 'set_setting' && args?.key === key) {
          return new Promise<void>((resolve) => {
            finishSave = resolve;
            pendingSaves.push(resolve);
          });
        }
        return undefined;
      }) as typeof invoke);
      await act(async () => {
        root.render(<TranslationSettings />);
      });
    };

    const clickPrefetchToggle = async () => {
      const toggle = container.querySelectorAll<HTMLButtonElement>('[role="switch"]')[1];
      await act(async () => {
        toggle.click();
      });
    };

    beforeEach(() => {
      vi.useFakeTimers();
      pendingSaves = [];
      useTranslationStore.setState({ prefetchChoice: null, prefetchUnsaved: false });
    });

    afterEach(async () => {
      // The save queue outlives the component, so finish every write before the next test.
      while (pendingSaves.length > 0) {
        await act(async () => {
          pendingSaves.shift()!();
        });
      }
      vi.useRealTimers();
    });

    it('saves the opt-out at once, also right after a text edit', async () => {
      await renderWithStoredValue('true');
      const textarea = container.querySelector('textarea')!;
      const setValue = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value')!.set!;
      await act(async () => {
        setValue.call(textarea, 'edited prompt');
        textarea.dispatchEvent(new Event('input', { bubbles: true }));
      });

      await clickPrefetchToggle();

      expect(keySaves()).toEqual([['set_setting', { key, value: 'false' }]]);
    });

    it('sends the reset revision of the loaded settings, without which the backend refuses the save', async () => {
      await renderWithStoredValue('true', [{ key: 'reset_revision', value: '7' }]);

      await clickPrefetchToggle();

      expect(keySaves()).toEqual([['set_setting', { key, value: 'false', resetRevision: '7' }]]);
    });

    it('leaves the key out of the debounced save', async () => {
      await renderWithStoredValue('true');
      await act(async () => {
        await vi.advanceTimersByTimeAsync(500);
      });
      expect(keySaves()).toHaveLength(0);

      await clickPrefetchToggle();
      await act(async () => {
        await vi.advanceTimersByTimeAsync(500);
      });

      expect(keySaves()).toHaveLength(1);
    });

    const remount = async () => {
      act(() => {
        root.unmount();
      });
      root = createRoot(container);
      await act(async () => {
        root.render(<TranslationSettings />);
      });
    };

    const isSwitchedOn = () =>
      container.querySelectorAll('[role="switch"]')[1].getAttribute('aria-checked') === 'true';

    const finishAllSaves = async () => {
      while (pendingSaves.length > 0) {
        await act(async () => {
          pendingSaves.shift()!();
        });
      }
    };

    it('keeps the writes in click order across a remount', async () => {
      await renderWithStoredValue('true');
      await clickPrefetchToggle();
      await clickPrefetchToggle();
      await remount();
      await clickPrefetchToggle();
      // The new mount queues behind the writes of the old one.
      expect(keySaves()).toHaveLength(1);
      await finishAllSaves();

      expect(keySaves().map(([, args]) => (args as { value: string }).value)).toEqual([
        'false',
        'true',
        'false',
      ]);
      expect(isSwitchedOn()).toBe(false);
    });

    it('shows the last selection when a remount still reads the old value', async () => {
      await renderWithStoredValue('true');
      await clickPrefetchToggle();

      await remount();

      expect(isSwitchedOn()).toBe(false);
    });

    it('keeps saving after a failed write', async () => {
      await renderWithStoredValue('true');
      invokeMock.mockRejectedValueOnce(new Error('disk full'));

      await clickPrefetchToggle();
      await clickPrefetchToggle();

      expect(keySaves().at(-1)).toEqual(['set_setting', { key, value: 'true' }]);
    });

    const unsavedNotice = () => container.querySelector('[role="alert"]');

    it('shows that a failed write left the setting unsaved, and saves it again on request', async () => {
      await renderWithStoredValue('true');
      invokeMock.mockRejectedValueOnce(new Error('disk full'));

      await clickPrefetchToggle();

      expect(unsavedNotice()).not.toBeNull();
      expect(isSwitchedOn()).toBe(false);
      // The opt-out still holds for this session.
      expect(useTranslationStore.getState().prefetchChoice).toBe(false);

      // The notice does not go away with the settings screen.
      await remount();
      expect(unsavedNotice()).not.toBeNull();

      const saveAgain = unsavedNotice()!.querySelector('button')!;
      await act(async () => {
        saveAgain.click();
      });
      expect(keySaves().at(-1)).toEqual(['set_setting', { key, value: 'false' }]);
      // Still unsaved until the write ends.
      expect(unsavedNotice()).not.toBeNull();

      await finishAllSaves();

      expect(unsavedNotice()).toBeNull();
      expect(isSwitchedOn()).toBe(false);
    });

    it('shows the notice for a failed write of either selection', async () => {
      await renderWithStoredValue('false');
      invokeMock.mockRejectedValueOnce(new Error('disk full'));

      await clickPrefetchToggle();

      expect(unsavedNotice()).not.toBeNull();
      expect(isSwitchedOn()).toBe(true);
    });

    it('shows the notice again when a write fails after one that was saved', async () => {
      await renderWithStoredValue('true');
      await clickPrefetchToggle();
      await finishAllSaves();
      expect(unsavedNotice()).toBeNull();
      invokeMock.mockRejectedValueOnce(new Error('disk full'));

      await clickPrefetchToggle();

      expect(unsavedNotice()).not.toBeNull();
    });

    it('removes the notice when a later selection is saved', async () => {
      await renderWithStoredValue('true');
      invokeMock.mockRejectedValueOnce(new Error('disk full'));
      await clickPrefetchToggle();

      await clickPrefetchToggle();
      await finishAllSaves();

      expect(unsavedNotice()).toBeNull();
      expect(isSwitchedOn()).toBe(true);
    });

    it('suppresses prefetches before the save finishes and allows them again when switched on', async () => {
      await renderWithStoredValue('true');

      await clickPrefetchToggle();
      expect(useTranslationStore.getState().prefetchChoice).toBe(false);

      await act(async () => {
        finishSave();
      });
      await clickPrefetchToggle();

      expect(useTranslationStore.getState().prefetchChoice).toBe(true);
      expect(keySaves().at(-1)).toEqual(['set_setting', { key, value: 'true' }]);
    });

    it('writes a quick on and off in the order of the clicks', async () => {
      await renderWithStoredValue('false');

      await clickPrefetchToggle();
      await clickPrefetchToggle();
      // The second write waits for the first, so the first cannot land last.
      expect(keySaves()).toEqual([['set_setting', { key, value: 'true' }]]);

      await act(async () => {
        finishSave();
      });

      expect(keySaves()).toEqual([
        ['set_setting', { key, value: 'true' }],
        ['set_setting', { key, value: 'false' }],
      ]);
    });

    it('cannot be switched before the stored value is loaded', async () => {
      let finishLoad: (settings: { key: string; value: string }[]) => void = () => {};
      invokeMock.mockImplementation((async (command: string) => {
        if (command === 'get_settings') {
          return new Promise<{ key: string; value: string }[]>((resolve) => {
            finishLoad = resolve;
          });
        }
        return undefined;
      }) as typeof invoke);
      await act(async () => {
        root.render(<TranslationSettings />);
      });

      await clickPrefetchToggle();
      expect(keySaves()).toHaveLength(0);

      await act(async () => {
        finishLoad([{ key, value: 'true' }]);
      });
      await clickPrefetchToggle();

      expect(keySaves()).toEqual([['set_setting', { key, value: 'false' }]]);
    });
  });
});
