import { describe, expect, it, vi } from 'vitest';
import { loadUILanguageFlow, saveUILanguageFlow } from './useUILanguage';
import { resumeAfterResetAll, suspendForResetAll } from '../utils/resetAllGate';

describe('loadUILanguageFlow', () => {
  it('loads a persisted English UI language from settings', async () => {
    const invokeMock = vi.fn(async () => [
      { key: 'ui_language', value: 'en' },
    ]);
    const setLanguage = vi.fn();

    await loadUILanguageFlow(invokeMock as never, setLanguage);

    expect(invokeMock).toHaveBeenCalledWith('get_settings');
    expect(setLanguage).toHaveBeenCalledWith('en');
  });

  it('ignores unsupported language values and keeps the current language', async () => {
    const invokeMock = vi.fn(async () => [
      { key: 'ui_language', value: 'jp' },
    ]);
    const setLanguage = vi.fn();

    await loadUILanguageFlow(invokeMock as never, setLanguage);

    expect(setLanguage).not.toHaveBeenCalled();
  });

  it('ignores a stale persisted language after the user already changed the UI language', async () => {
    const invokeMock = vi.fn(async () => [
      { key: 'ui_language', value: 'ko' },
    ]);
    const setLanguage = vi.fn();

    await loadUILanguageFlow(
      invokeMock as never,
      setLanguage,
      () => false,
    );

    expect(setLanguage).not.toHaveBeenCalled();
  });
});

describe('saveUILanguageFlow', () => {
  it('loads the current reset revision for a new language choice in a still-open window', async () => {
    const invokeMock = vi.fn()
      .mockResolvedValueOnce([{ key: 'reset_revision', value: '123' }])
      .mockResolvedValueOnce([{ key: 'reset_revision', value: '456' }]);
    await loadUILanguageFlow(invokeMock as never, vi.fn());
    await saveUILanguageFlow(invokeMock as never, 'en');
    expect(invokeMock).toHaveBeenCalledWith('set_setting', {
      key: 'ui_language', value: 'en', resetRevision: '456',
    });
  });

  it('persists the selected UI language into settings', async () => {
    const invokeMock = vi.fn(async () => []);

    await saveUILanguageFlow(invokeMock as never, 'en');

    expect(invokeMock).toHaveBeenCalledWith('set_setting', {
      key: 'ui_language',
      value: 'en',
    });
  });
});

describe('saveUILanguageFlow during Reset All', () => {
  it('holds the language save while a reset runs and writes it after the reset failed', async () => {
    const invokeMock = vi.fn(async () => []);
    await suspendForResetAll();

    await saveUILanguageFlow(invokeMock as never, 'en');
    expect(invokeMock).not.toHaveBeenCalled();

    resumeAfterResetAll();
    await Promise.resolve();
    expect(invokeMock).toHaveBeenCalledWith('set_setting', { key: 'ui_language', value: 'en' });
  });
});
