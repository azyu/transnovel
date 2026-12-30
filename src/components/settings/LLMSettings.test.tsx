import { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { invoke } from '@tauri-apps/api/core';
import { LLMSettings } from './LLMSettings';
import { messages } from '../../i18n';
import { unsavedLlm } from './llm/unsavedEdits';
import { useTranslationStore } from '../../stores/translationStore';
import { useUIStore } from '../../stores/uiStore';
import { resumeAfterResetAll, suspendForResetAll } from '../../utils/resetAllGate';

vi.mock('@tauri-apps/api/core', () => ({
  invoke: vi.fn(),
}));

vi.mock('@tauri-apps/plugin-dialog', () => ({
  ask: vi.fn(async () => true),
}));

let providerModalProps: { isOpen: boolean; disabled?: boolean } | null = null;
let modelModalProps: { isOpen: boolean; disabled?: boolean } | null = null;

vi.mock('./llm/ProviderModal', () => ({
  ProviderModal: (props: { isOpen: boolean; disabled?: boolean }) => {
    providerModalProps = props;
    if (!props.isOpen) return null;
    return <div data-testid="provider-modal" data-disabled={props.disabled ? 'true' : 'false'} />;
  },
}));

vi.mock('./llm/ModelModal', () => ({
  ModelModal: (props: { isOpen: boolean; disabled?: boolean }) => {
    modelModalProps = props;
    if (!props.isOpen) return null;
    return <div data-testid="model-modal" data-disabled={props.disabled ? 'true' : 'false'} />;
  },
}));

type Entry = Record<string, unknown> & { id: string };
type Changes = {
  providers?: { changed: Entry[]; removedIds: string[] };
  models?: { changed: Entry[]; removedIds: string[] };
  activeModelId?: string;
  useStreaming?: boolean;
};
const changesOf = (args: unknown) => (args as { changes: Changes }).changes;

/** `save_llm_settings` of the backend, applied to its settings view. */
const applyChanges = (view: Record<string, string>, changes: Changes) => {
  const merge = (key: string, list: Changes['providers']) => {
    let entries = JSON.parse(view[key] ?? '[]') as Entry[];
    entries = entries.filter(({ id }) => !list?.removedIds.includes(id));
    for (const { apiKey, ...entry } of list?.changed ?? []) {
      const index = entries.findIndex(({ id }) => id === entry.id);
      const saved = key === 'llm_providers'
        ? { ...entry, apiKeyConfigured: Boolean(apiKey) || Boolean(entry.apiKeyConfigured) }
        : entry;
      if (index >= 0) entries[index] = saved;
      else entries.push(saved);
    }
    return entries;
  };
  const models = merge('llm_models', changes.models).filter(
    ({ providerId }) => !changes.providers?.removedIds.includes(providerId as string),
  );
  view.llm_providers = JSON.stringify(merge('llm_providers', changes.providers));
  view.llm_models = JSON.stringify(models);
  const exists = (id?: string) => models.some((model) => model.id === id);
  view.active_model_id = [changes.activeModelId, view.active_model_id, models[0]?.id].find(exists) ?? '';
  if (changes.useStreaming !== undefined) view.use_streaming = String(changes.useStreaming);
};
const toSettings = (view: Record<string, string>) => Object.entries(view).map(([key, value]) => ({ key, value }));

describe('LLMSettings', () => {
  const invokeMock = vi.mocked(invoke);
  let container: HTMLDivElement;
  let root: Root;
  let consoleErrorSpy: ReturnType<typeof vi.spyOn>;
  let originalSettingsMessages: unknown;

  const managedSettings = [
    {
      key: 'llm_providers',
      value: JSON.stringify([
        {
          id: 'provider-1',
          type: 'custom',
          name: 'Provider A',
          apiKey: 'sk-test',
          baseUrl: 'https://example.com/v1',
        },
      ]),
    },
    {
      key: 'llm_models',
      value: JSON.stringify([
        {
          id: 'model-1',
          name: 'Model A',
          providerId: 'provider-1',
          modelId: 'gemma-4',
        },
      ]),
    },
    { key: 'active_model_id', value: 'model-1' },
    { key: 'use_streaming', value: 'true' },
    { key: 'llm_config_managed', value: 'true' },
    { key: 'llm_config_path', value: '/Users/test/.config/transnovel/config.yaml' },
  ];

  const unlockedSettings = managedSettings.filter((setting) => setting.key !== 'llm_config_managed' && setting.key !== 'llm_config_path');

  beforeEach(() => {
    consoleErrorSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
    providerModalProps = null;
    modelModalProps = null;

    container = document.createElement('div');
    document.body.appendChild(container);
    root = createRoot(container);

    useUIStore.setState({ theme: 'dark', language: 'ko', toast: null });
    useTranslationStore.setState({ isTranslating: false });
    originalSettingsMessages = messages.settings;
  });

  afterEach(() => {
    act(() => {
      root.unmount();
    });
    container.remove();
    unsavedLlm.discard();
    consoleErrorSpy.mockRestore();
    (messages as { settings: unknown }).settings = originalSettingsMessages;
    vi.clearAllMocks();
    vi.useRealTimers();
  });

  it('keeps the surface locked during load and does not flush a stale autosave after managed mode engages', async () => {
    vi.useFakeTimers();

    let resolveSettings!: (value: typeof managedSettings) => void;
    const settingsPromise = new Promise<typeof managedSettings>((resolve) => {
      resolveSettings = resolve;
    });

    invokeMock.mockImplementation(async (command: string) => {
      if (command === 'get_settings') {
        return settingsPromise;
      }

      return undefined;
    });

    await act(async () => {
      root.render(<LLMSettings />);
    });

    await act(async () => {
      await Promise.resolve();
    });

    const addProviderButtonBeforeLoad = Array.from(container.querySelectorAll('button')).find((button) =>
      button.textContent?.includes('+ 추가'),
    ) as HTMLButtonElement | undefined;
    expect(addProviderButtonBeforeLoad).toBeTruthy();
    expect(addProviderButtonBeforeLoad).toBeDisabled();

    const streamingToggleBeforeLoad = container.querySelector('button[role="switch"]') as HTMLButtonElement | null;
    expect(streamingToggleBeforeLoad).toBeTruthy();
    expect(streamingToggleBeforeLoad).toBeDisabled();

    await act(async () => {
      resolveSettings(managedSettings);
      await settingsPromise;
      await Promise.resolve();
    });

    const addProviderButtonAfterLoad = Array.from(container.querySelectorAll('button')).find((button) =>
      button.textContent?.includes('+ 추가'),
    ) as HTMLButtonElement | undefined;
    expect(addProviderButtonAfterLoad).toBeTruthy();
    expect(addProviderButtonAfterLoad).toBeDisabled();

    const setSettingCallsBeforeUnmount = invokeMock.mock.calls.filter(([command]) => command === 'save_llm_settings');
    expect(setSettingCallsBeforeUnmount).toHaveLength(0);

    await act(async () => {
      root.unmount();
    });

    await act(async () => {
      vi.runOnlyPendingTimers();
    });

    const setSettingCallsAfterUnmount = invokeMock.mock.calls.filter(([command]) => command === 'save_llm_settings');
    expect(setSettingCallsAfterUnmount).toHaveLength(0);
  });

  it('shows a configuration error and keeps the surface locked when get_settings fails', async () => {
    invokeMock.mockImplementation(async (command: string) => {
      if (command === 'get_settings') {
        throw new Error('config.yaml 파싱 실패 (/Users/test/.config/transnovel/config.yaml)');
      }

      return undefined;
    });

    await act(async () => {
      root.render(<LLMSettings />);
    });

    await act(async () => {
      await Promise.resolve();
    });

    expect(container.textContent).toContain('LLM 설정을 불러오지 못했습니다.');
    expect(container.textContent).toContain('config.yaml');

    const providerAddButton = Array.from(container.querySelectorAll('button')).find((button) =>
      button.textContent?.includes('+ 추가'),
    ) as HTMLButtonElement | undefined;
    expect(providerAddButton).toBeTruthy();
    expect(providerAddButton).toBeDisabled();

    const modelAddButton = Array.from(container.querySelectorAll('button')).find(
      (button) => button !== providerAddButton && button.textContent?.includes('+ 추가'),
    ) as HTMLButtonElement | undefined;
    expect(modelAddButton).toBeTruthy();
    expect(modelAddButton).toBeDisabled();

    const streamingToggle = container.querySelector('button[role="switch"]') as HTMLButtonElement | null;
    expect(streamingToggle).toBeTruthy();
    expect(streamingToggle).toBeDisabled();

    expect(container.querySelector('button[aria-label$="수정"]')).toBeNull();
    expect(container.querySelector('button[aria-label$="삭제"]')).toBeNull();
  });

  it('shows a generic load error when get_settings fails for a non-config reason', async () => {
    invokeMock.mockImplementation(async (command: string) => {
      if (command === 'get_settings') {
        throw new Error('database connection failed');
      }

      return undefined;
    });

    await act(async () => {
      root.render(<LLMSettings />);
    });

    await act(async () => {
      await Promise.resolve();
    });

    expect(container.textContent).toContain('LLM 설정을 불러오지 못했습니다.');
    expect(container.textContent).toContain('database connection failed');
    expect(container.textContent).not.toContain('config.yaml');
  });

  it('locks the full LLM settings surface when config.yaml manages the settings', async () => {
    invokeMock.mockImplementation(async (command: string) => {
      if (command === 'get_settings') {
        return managedSettings;
      }

      return undefined;
    });

    await act(async () => {
      root.render(<LLMSettings />);
    });

    await act(async () => {
      await Promise.resolve();
    });

    expect(container.textContent).toContain('/Users/test/.config/transnovel/config.yaml');
    expect(container.textContent).toContain('config.yaml');

    const providerAddButton = Array.from(container.querySelectorAll('button')).find((button) =>
      button.textContent?.includes('+ 추가'),
    );
    expect(providerAddButton).toBeTruthy();
    expect(providerAddButton).toBeDisabled();

    const providerEditButton = container.querySelector('button[aria-label="Provider A 수정"]') as HTMLButtonElement | null;
    expect(providerEditButton).toBeTruthy();
    expect(providerEditButton).toBeDisabled();

    const providerDeleteButton = container.querySelector('button[aria-label="Provider A 삭제"]') as HTMLButtonElement | null;
    expect(providerDeleteButton).toBeTruthy();
    expect(providerDeleteButton).toBeDisabled();

    const modelSelectButton = Array.from(container.querySelectorAll('button')).find((button) =>
      button.textContent?.includes('Model A'),
    ) as HTMLButtonElement | undefined;
    expect(modelSelectButton).toBeTruthy();
    expect(modelSelectButton).toBeDisabled();

    const modelEditButton = container.querySelector('button[aria-label="Model A 수정"]') as HTMLButtonElement | null;
    expect(modelEditButton).toBeTruthy();
    expect(modelEditButton).toBeDisabled();

    const modelDeleteButton = container.querySelector('button[aria-label="Model A 삭제"]') as HTMLButtonElement | null;
    expect(modelDeleteButton).toBeTruthy();
    expect(modelDeleteButton).toBeDisabled();

    const streamingToggle = container.querySelector('button[role="switch"]') as HTMLButtonElement | null;
    expect(streamingToggle).toBeTruthy();
    expect(streamingToggle).toBeDisabled();
  });

  it('keeps the settings surface editable when config.yaml is not managing it', async () => {
    invokeMock.mockImplementation(async (command: string) => {
      if (command === 'get_settings') {
        return unlockedSettings;
      }

      return undefined;
    });

    await act(async () => {
      root.render(<LLMSettings />);
    });

    await act(async () => {
      await Promise.resolve();
    });

    expect(container.textContent).not.toContain('config.yaml이 이 LLM 설정을 관리하고 있습니다.');

    const providerAddButton = Array.from(container.querySelectorAll('button')).find((button) =>
      button.textContent?.includes('+ 추가'),
    );
    expect(providerAddButton).toBeTruthy();
    expect(providerAddButton).not.toBeDisabled();

    const streamingToggle = container.querySelector('button[role="switch"]') as HTMLButtonElement | null;
    expect(streamingToggle).toBeTruthy();
    expect(streamingToggle).not.toBeDisabled();
  });

  it('names the streaming switch from its visible heading and exposes a focus-visible ring', async () => {
    invokeMock.mockImplementation(async (command: string) => {
      if (command === 'get_settings') {
        return unlockedSettings;
      }

      return undefined;
    });

    await act(async () => {
      root.render(<LLMSettings />);
      await Promise.resolve();
    });

    const streamingHeading = Array.from(container.querySelectorAll('h3')).find((heading) =>
      heading.textContent?.includes('스트리밍 모드'),
    );
    const streamingToggle = container.querySelector('button[role="switch"]');

    expect(streamingHeading).toHaveAttribute('id', 'llm-streaming-heading');
    expect(streamingToggle).toHaveAttribute('aria-labelledby', 'llm-streaming-heading');
    expect(streamingToggle?.className).toContain('focus-visible:ring-2');
  });

  it('propagates the managed lock into the modal surfaces after load', async () => {
    let resolveSettings!: (value: typeof managedSettings) => void;
    const settingsPromise = new Promise<typeof managedSettings>((resolve) => {
      resolveSettings = resolve;
    });

    invokeMock.mockImplementation(async (command: string) => {
      if (command === 'get_settings') {
        return settingsPromise;
      }

      return undefined;
    });

    await act(async () => {
      root.render(<LLMSettings />);
    });

    await act(async () => {
      resolveSettings(managedSettings);
      await settingsPromise;
      await Promise.resolve();
    });

    expect(providerModalProps).toMatchObject({ isOpen: false, disabled: true });
    expect(modelModalProps).toMatchObject({ isOpen: false, disabled: true });
  });

  it('renders llm surface labels from settings i18n messages', async () => {
    const originalSettings = originalSettingsMessages as typeof messages.settings;
    (messages as { settings: unknown }).settings = {
      ...originalSettings,
      llm: {
        ...originalSettings.llm,
        title: 'LLM title sentinel',
        description: 'LLM description sentinel',
        managed: {
          title: 'Managed title sentinel',
          currentFile: (path: string) => `Managed path sentinel: ${path}`,
          lockedDescription: 'Managed locked sentinel',
        },
        providers: {
          title: 'Providers title sentinel',
          add: 'Add provider sentinel',
          deleteConfirm: (count: number) => `Delete provider sentinel ${count}`,
          deleteTitle: 'Delete provider title sentinel',
        },
        models: {
          title: 'Models title sentinel',
          add: 'Add model sentinel',
          deleteConfirm: 'Delete model sentinel',
          deleteTitle: 'Delete model title sentinel',
          changeBlockedWhileTranslating: 'Model change blocked sentinel',
        },
        streaming: {
          title: 'Streaming title sentinel',
          description: 'Streaming description sentinel',
        },
      },
    };

    invokeMock.mockImplementation(async (command: string) => {
      if (command === 'get_settings') {
        return managedSettings;
      }

      return undefined;
    });

    await act(async () => {
      root.render(<LLMSettings />);
    });

    await act(async () => {
      await Promise.resolve();
    });

    expect(container.textContent).toContain('LLM title sentinel');
    expect(container.textContent).toContain('LLM description sentinel');
    expect(container.textContent).toContain('Managed title sentinel');
    expect(container.textContent).toContain('Managed path sentinel: /Users/test/.config/transnovel/config.yaml');
    expect(container.textContent).toContain('Providers title sentinel');
    expect(container.textContent).toContain('Add provider sentinel');
    expect(container.textContent).toContain('Models title sentinel');
    expect(container.textContent).toContain('Add model sentinel');
    expect(container.textContent).toContain('Streaming title sentinel');
    expect(container.textContent).toContain('Streaming description sentinel');
  });

  it('shows an error and keeps the active model when selecting another model during translation', async () => {
    const settingsWithTwoModels = unlockedSettings.map((setting) =>
      setting.key === 'llm_models'
        ? {
            ...setting,
            value: JSON.stringify([
              {
                id: 'model-1',
                name: 'Model A',
                providerId: 'provider-1',
                modelId: 'gemma-4',
              },
              {
                id: 'model-2',
                name: 'Model B',
                providerId: 'provider-1',
                modelId: 'gemma-5',
              },
            ]),
          }
        : setting,
    );

    useTranslationStore.setState({ isTranslating: true });
    invokeMock.mockImplementation(async (command: string) => {
      if (command === 'get_settings') {
        return settingsWithTwoModels;
      }

      return undefined;
    });

    await act(async () => {
      root.render(<LLMSettings />);
    });

    await act(async () => {
      await Promise.resolve();
    });

    const modelBButton = Array.from(container.querySelectorAll('button')).find((button) =>
      button.textContent?.includes('Model B'),
    ) as HTMLButtonElement | undefined;
    expect(modelBButton).toBeTruthy();

    await act(async () => {
      modelBButton?.click();
    });

    expect(useUIStore.getState().toast).toEqual({
      message: '현재 번역 중이라 모델을 변경할 수 없습니다.',
      type: 'error',
      detail: undefined,
    });

    const activeModelSaveCalls = invokeMock.mock.calls.filter(
      ([command, payload]) =>
        command === 'save_llm_settings' && changesOf(payload).activeModelId === 'model-2',
    );
    expect(activeModelSaveCalls).toHaveLength(0);
  });
  describe('deleting an OpenAI OAuth provider', () => {
    const oauthSettings = unlockedSettings.map((setting) =>
      setting.key === 'llm_providers'
        ? {
            ...setting,
            value: JSON.stringify([
              ...JSON.parse(setting.value),
              { id: 'provider-oauth', type: 'openai-oauth', name: 'ChatGPT OAuth', apiKey: '', baseUrl: '' },
            ]),
          }
        : setting,
    );

    const renderAndDelete = async (signOut: () => Promise<unknown>) => {
      invokeMock.mockImplementation(async (command: string) => {
        if (command === 'get_settings') return oauthSettings;
        if (command === 'check_openai_oauth_status') return { authenticated: true, email: null };
        if (command === 'sign_out_openai_oauth') return signOut();
        return undefined;
      });

      await act(async () => {
        root.render(<LLMSettings />);
      });
      await act(async () => {
        await Promise.resolve();
      });

      const deleteButton = container.querySelector('button[aria-label="ChatGPT OAuth 삭제"]') as HTMLButtonElement | null;
      expect(deleteButton).toBeTruthy();
      await act(async () => {
        deleteButton?.click();
      });
      await act(async () => {
        await Promise.resolve();
      });
    };

    it('signs out before removing the provider', async () => {
      await renderAndDelete(async () => undefined);

      expect(invokeMock).toHaveBeenCalledWith('sign_out_openai_oauth', { providerId: 'provider-oauth' });
      expect(container.textContent).not.toContain('ChatGPT OAuth');
      expect(container.textContent).toContain('Provider A');
    });

    it('keeps the provider and shows the error when sign-out fails', async () => {
      await renderAndDelete(async () => {
        throw '운영체제 보안 저장소에 접근할 수 없습니다.';
      });

      expect(container.textContent).toContain('ChatGPT OAuth');
      expect(useUIStore.getState().toast).toEqual({
        message: '운영체제 보안 저장소에 접근할 수 없습니다.',
        type: 'error',
        detail: undefined,
      });
    });
  });

  it.each(['closes', 'closes before the older status arrives'])(
    'shows the account of a sign-in in the provider modal after the modal %s',
    async (order) => {
      const statuses: ((email: string) => void)[] = [];
      invokeMock.mockImplementation(async (command: string) => {
        if (command === 'get_settings') {
          return [{
            key: 'llm_providers',
            value: JSON.stringify([{ id: 'p-oauth', type: 'openai-oauth', name: 'Codex', baseUrl: '' }]),
          }];
        }
        if (command === 'check_openai_oauth_status') {
          return new Promise((resolve) => {
            statuses.push((email) => resolve({ authenticated: true, email }));
          });
        }
        return undefined;
      });
      await act(async () => {
        root.render(<LLMSettings />);
      });
      expect(statuses).toHaveLength(1);
      if (order === 'closes') await act(async () => statuses[0]('a@example.com'));

      await act(async () => {
        (container.querySelector('button[aria-label="Codex 수정"]') as HTMLButtonElement).click();
      });
      expect(providerModalProps?.isOpen).toBe(true);
      // The sign-in is stored when it completes, so closing without a save also changes the account.
      await act(async () => {
        (providerModalProps as unknown as { onClose: () => void }).onClose();
      });
      expect(statuses).toHaveLength(2);
      await act(async () => statuses[1]('b@example.com'));
      await act(async () => statuses[0]('a@example.com'));

      expect(container.textContent).toContain('b@example.com');
      expect(container.textContent).not.toContain('a@example.com');
    },
  );

  it('saves only the setting that the user changed', async () => {
    vi.useFakeTimers();
    const viewProviders = [
      { id: 'p-saved', type: 'gemini', name: 'Saved', baseUrl: '', apiKeyConfigured: true },
      { id: 'p-oauth', type: 'openai-oauth', name: 'Codex', baseUrl: '', apiKeyConfigured: false },
    ];
    invokeMock.mockImplementation(async (command: string) => {
      if (command === 'get_settings') {
        return [
          { key: 'llm_providers', value: JSON.stringify(viewProviders) },
          { key: 'llm_models', value: '[]' },
          { key: 'use_streaming', value: 'false' },
        ];
      }
      if (command === 'save_llm_settings') {
        return [{ key: 'llm_providers', value: JSON.stringify(viewProviders) }, { key: 'use_streaming', value: 'true' }];
      }
      return undefined;
    });

    await act(async () => {
      root.render(<LLMSettings />);
    });
    await act(async () => {
      await Promise.resolve();
    });
    await act(async () => {
      (container.querySelector('button[role="switch"]') as HTMLButtonElement).click();
    });
    await act(async () => {
      vi.advanceTimersByTime(300);
      await Promise.resolve();
    });

    const saves = invokeMock.mock.calls.filter(([command]) => command === 'save_llm_settings');
    expect(saves.map(([, args]) => args)).toEqual([
      { resetRevision: undefined, changes: { useStreaming: true } },
    ]);
    expect(container.textContent).toContain('••••••••');
  });

  describe('a key typed in this session', () => {
    const typedProvider = {
      id: 'p-g',
      type: 'gemini',
      name: 'G',
      baseUrl: '',
      apiKey: 'fake-typed-157',
      apiKeyConfigured: false,
    };

    /** Runs the autosave timers and the saves they start. Each step is its own act scope, because
     *  React schedules the next autosave timer only when an act scope ends. */
    const settle = async () => {
      for (let i = 0; i < 4; i += 1) {
        await act(async () => {
          await vi.advanceTimersByTimeAsync(300);
        });
      }
    };

    const providerSaves = () =>
      invokeMock.mock.calls
        .filter(([command, args]) => command === 'save_llm_settings' && changesOf(args).providers)
        .map(([, args]) => changesOf(args).providers!.changed);

    const runSession = async (failKeySave: boolean) => {
      vi.useFakeTimers();
      let failNext = failKeySave;
      const view: Record<string, string> = {
        llm_providers: JSON.stringify([{ id: 'p-g', type: 'gemini', name: 'G', baseUrl: '', apiKeyConfigured: false }]),
      };
      invokeMock.mockImplementation(async (command: string, args?: unknown) => {
        if (command === 'get_settings') {
          return [
            {
              key: 'llm_providers',
              value: JSON.stringify([{ id: 'p-g', type: 'gemini', name: 'G', baseUrl: '', apiKeyConfigured: false }]),
            },
            { key: 'llm_models', value: '[]' },
          ];
        }
        if (command === 'save_llm_settings') {
          if (failNext && JSON.stringify(args).includes('fake-typed-157')) {
            failNext = false;
            throw new Error('database is locked');
          }
          applyChanges(view, changesOf(args));
          return toSettings(view);
        }
        return undefined;
      });

      await act(async () => {
        root.render(<LLMSettings />);
      });
      await settle();
      await act(async () => {
        (providerModalProps as unknown as { onSave: (p: unknown) => void }).onSave(typedProvider);
      });
      await settle();
      // An unrelated preference change autosaves the provider list again.
      await act(async () => {
        (container.querySelector('button[role="switch"]') as HTMLButtonElement).click();
      });
      await settle();
      return providerSaves();
    };

    it('is sent once and only the configured status stays after the save succeeds', async () => {
      const saves = await runSession(false);
      expect(saves).toHaveLength(1);
      expect(saves[0]).toEqual([typedProvider]);
      expect(container.textContent).toContain('••••••••');
    });

    it('is sent again by the next save after a failed save', async () => {
      const saves = await runSession(true);
      expect(saves).toEqual([[typedProvider], [typedProvider]]);
      expect(container.textContent).toContain('••••••••');
    });
  });

  describe('pending keys across edits before a save settles', () => {
    type Deferred = { resolve: () => void; reject: (error: Error) => void };

    const settle = async () => {
      for (let i = 0; i < 4; i += 1) {
        await act(async () => {
          await vi.advanceTimersByTimeAsync(300);
        });
      }
    };
    const modal = () =>
      providerModalProps as unknown as {
        onSave: (provider: unknown) => void;
        editingProvider: Record<string, unknown> | null;
      };
    const providerSaves = () =>
      invokeMock.mock.calls
        .filter(([command, args]) => command === 'save_llm_settings' && changesOf(args).providers)
        .map(([, args]) => changesOf(args).providers!.changed[0]);

    let inFlight = 0;
    let maxInFlight = 0;
    let outstanding: Deferred[] = [];

    afterEach(() => {
      // The reset gate tracks saves across tests; leave none running and the gate open.
      for (const deferred of outstanding) deferred.resolve();
      resumeAfterResetAll();
    });

    /** Loads one Gemini provider; every llm_providers save waits until the test settles it. */
    const start = async () => {
      vi.useFakeTimers();
      inFlight = 0;
      maxInFlight = 0;
      const pending: Deferred[] = [];
      outstanding = pending;
      const view: Record<string, string> = {
        llm_providers: JSON.stringify([{ id: 'p-g', type: 'gemini', name: 'G', baseUrl: '', apiKeyConfigured: false }]),
      };
      invokeMock.mockImplementation((command: string, args?: unknown) => {
        if (command === 'get_settings') {
          return Promise.resolve([
            {
              key: 'llm_providers',
              value: JSON.stringify([{ id: 'p-g', type: 'gemini', name: 'G', baseUrl: '', apiKeyConfigured: false }]),
            },
            { key: 'llm_models', value: '[]' },
          ]);
        }
        if (command === 'save_llm_settings' && !changesOf(args).providers) {
          applyChanges(view, changesOf(args));
          return Promise.resolve(toSettings(view));
        }
        if (command === 'save_llm_settings') {
          inFlight += 1;
          maxInFlight = Math.max(maxInFlight, inFlight);
          return new Promise((resolve, reject) => {
            let settled = false;
            const done = () => {
              if (settled) return false;
              settled = true;
              inFlight -= 1;
              return true;
            };
            pending.push({
              resolve: () => {
                if (!done()) return;
                applyChanges(view, changesOf(args));
                resolve(toSettings(view));
              },
              reject: (error) => {
                if (done()) reject(error);
              },
            });
          });
        }
        return Promise.resolve(undefined);
      });
      await act(async () => {
        root.render(<LLMSettings />);
      });
      await settle();
      return pending;
    };
    const finish = async (deferred: Deferred, error?: Error) => {
      await act(async () => {
        if (error) deferred.reject(error);
        else deferred.resolve();
      });
      await settle();
    };
    /** Settles every save from `from` on, including saves queued while settling. */
    const finishAll = async (pending: Deferred[], from: number) => {
      for (let i = from; i < pending.length; i += 1) await finish(pending[i]);
    };
    const openEdit = async () => {
      await act(async () => {
        (container.querySelector('button[aria-label="G 수정"]') as HTMLButtonElement).click();
      });
    };
    const saveFromModal = async (provider: Record<string, unknown>) => {
      await act(async () => {
        modal().onSave({ id: 'p-g', type: 'gemini', name: 'G', baseUrl: '', ...provider });
      });
      await settle();
    };

    it('keeps a pending key through a reopened edit and stops sending it once stored', async () => {
      const pending = await start();
      await saveFromModal({ apiKey: 'fake-typed-157' });
      expect(providerSaves().at(-1)).toMatchObject({ apiKey: 'fake-typed-157' });

      // Reopened and renamed before the save settles: the modal sends no key; the save path keeps
      // it, and the rename is saved after the running save, without the key it stored.
      await openEdit();
      expect(modal().editingProvider).toMatchObject({ id: 'p-g' });
      // The provider list holds only a revision for the waiting key, never the key.
      expect(modal().editingProvider).not.toHaveProperty('apiKey');
      expect(modal().editingProvider).toHaveProperty('keyRevision');
      const savesBefore = providerSaves().length;
      await saveFromModal({ name: 'Renamed' });
      expect(providerSaves()).toHaveLength(savesBefore);

      await finish(pending[0]);
      expect(providerSaves().at(-1)).toMatchObject({ name: 'Renamed' });
      expect(providerSaves().at(-1)).not.toHaveProperty('apiKey');
      await finish(pending[1]);
      expect(modal().editingProvider).not.toHaveProperty('apiKey');
      expect(modal().editingProvider).not.toHaveProperty('keyRevision');
      expect(modal().editingProvider).toMatchObject({ apiKeyConfigured: true, name: 'Renamed' });

      const before = providerSaves().length;
      await saveFromModal({ name: 'Again' });
      await finishAll(pending, 2);
      const later = providerSaves().slice(before);
      expect(later.length).toBeGreaterThan(0);
      for (const saved of later) expect(saved).not.toHaveProperty('apiKey');
      expect(later.at(-1)).toMatchObject({ name: 'Again', apiKeyConfigured: true });

      // Another key destination: no configured key until a new one is typed.
      await saveFromModal({ type: 'openrouter', name: 'Again' });
      await finishAll(pending, 2);
      expect(providerSaves().at(-1)).toMatchObject({ type: 'openrouter', apiKeyConfigured: false });
      expect(providerSaves().at(-1)).not.toHaveProperty('apiKey');
    });

    it('sends a replacement key typed while the first save is pending', async () => {
      const pending = await start();
      await saveFromModal({ apiKey: 'fake-first-157' });
      await saveFromModal({ apiKey: 'fake-second-157' });

      await finish(pending[0]);
      expect(providerSaves().at(-1)).toMatchObject({ apiKey: 'fake-second-157' });
      await finish(pending[1]);
      await finishAll(pending, 2);

      expect(modal().editingProvider ?? null).toBeNull();
      expect(providerSaves()).toHaveLength(2);
      expect(container.textContent).toContain('••••••••');
    });

    it('keeps the key after a failed save and sends it with the next metadata edit', async () => {
      const pending = await start();
      await saveFromModal({ apiKey: 'fake-typed-157' });
      await finish(pending[0], new Error('database is locked'));

      await openEdit();
      await saveFromModal({ name: 'Renamed' });
      expect(providerSaves().at(-1)).toMatchObject({ name: 'Renamed', apiKey: 'fake-typed-157' });
      await finish(pending[1]);
      await finishAll(pending, 2);
      expect(modal().editingProvider).toMatchObject({ apiKeyConfigured: true });
      expect(modal().editingProvider).not.toHaveProperty('apiKey');
    });

    const toggleStreaming = async () => {
      await act(async () => {
        (container.querySelector('button[role="switch"]') as HTMLButtonElement).click();
      });
      await settle();
    };
    const streamingSaves = () =>
      invokeMock.mock.calls
        .filter(([command, args]) => command === 'save_llm_settings' && changesOf(args).useStreaming !== undefined)
        .map(([, args]) => String(changesOf(args).useStreaming));

    it('runs one provider save at a time and an unrelated edit does not resend the key', async () => {
      const pending = await start();
      await saveFromModal({ apiKey: 'fake-typed-157' });
      const savesBefore = providerSaves().length;

      await toggleStreaming();
      expect(providerSaves()).toHaveLength(savesBefore);

      await finish(pending[0]);
      expect(maxInFlight).toBe(1);
      expect(providerSaves()).toHaveLength(savesBefore);
      expect(container.textContent).toContain('••••••••');
      expect(streamingSaves().at(-1)).toBe('false');
    });

    it('sends the newest key typed while a save is pending, after that save settles', async () => {
      const pending = await start();
      await saveFromModal({ apiKey: 'fake-first-157' });
      const savesBefore = providerSaves().length;
      await saveFromModal({ apiKey: 'fake-second-157' });
      expect(providerSaves()).toHaveLength(savesBefore);

      await finish(pending[0]);
      const later = providerSaves().slice(savesBefore);
      expect(later[0]).toMatchObject({ apiKey: 'fake-second-157' });
      await finishAll(pending, 1);
      expect(maxInFlight).toBe(1);
      expect(providerSaves()).toHaveLength(savesBefore + 1);
    });

    it('lets Reset All wait for the running save and hold the next one', async () => {
      const pending = await start();
      await saveFromModal({ apiKey: 'fake-typed-157' });
      await saveFromModal({ name: 'Renamed' });
      await toggleStreaming();
      const savesBefore = providerSaves().length;

      let drained = false;
      const suspended = suspendForResetAll().then(() => {
        drained = true;
      });
      await act(async () => {
        await Promise.resolve();
      });
      expect(drained).toBe(false);
      await finish(pending[0]);
      await act(async () => {
        await suspended;
      });
      expect(drained).toBe(true);
      expect(providerSaves()).toHaveLength(savesBefore);

      resumeAfterResetAll();
      await settle();
      await finishAll(pending, 1);
      expect(providerSaves().length).toBeGreaterThan(savesBefore);
      for (const saved of providerSaves().slice(savesBefore)) expect(saved).not.toHaveProperty('apiKey');
      expect(streamingSaves().at(-1)).toBe('false');
    });

    it('keeps a failed key save across a language change and a later rename', async () => {
      const pending = await start();
      await saveFromModal({ apiKey: 'fake-pending-language-157' });
      await finish(pending[0], new Error('busy'));
      const saveCount = providerSaves().length;
      await act(async () => { useUIStore.setState({ language: 'en' }); });
      await settle();
      expect(providerSaves()).toHaveLength(saveCount);
      await saveFromModal({ name: 'Renamed' });
      await finishAll(pending, 1);
      expect(providerSaves()).toContainEqual(expect.objectContaining({
        name: 'Renamed', apiKey: 'fake-pending-language-157',
      }));
    });

    it('shows a localized error and keeps the key when the provider save fails', async () => {
      const pending = await start();
      await saveFromModal({ apiKey: 'fake-typed-157' });
      await finish(pending[0], new Error('저장된 프로바이더 설정을 읽을 수 없어 fake-raw-157'));

      const toast = useUIStore.getState().toast;
      expect(toast).toMatchObject({ type: 'error', message: messages.settings.autosave.failedToast });
      expect(JSON.stringify(toast)).not.toContain('fake-raw-157');
      expect(JSON.stringify(toast)).not.toContain('fake-typed-157');
      await saveFromModal({ name: 'Renamed' });
      expect(providerSaves().at(-1)).toMatchObject({ name: 'Renamed', apiKey: 'fake-typed-157' });
    });

    it('sends a key again when it is typed again after it was saved', async () => {
      const pending = await start();
      await saveFromModal({ apiKey: 'fake-typed-157' });
      await finishAll(pending, 0);
      const savesBefore = providerSaves().length;

      await saveFromModal({ apiKey: 'fake-typed-157' });
      await finishAll(pending, 0);

      expect(providerSaves()).toHaveLength(savesBefore + 1);
      expect(providerSaves().at(-1)).toMatchObject({ apiKey: 'fake-typed-157' });
      expect(providerSaves().at(-1)).not.toHaveProperty('keyRevision');
    });
  });

  describe('when Settings is reopened during a save', () => {
    type Save = { changed: Entry[]; removedIds: string[]; commit: () => void; fail: () => void };

    let stored: Record<string, string>;
    let providerSaves: Save[];
    let commands: string[];

    /** A backend that stores a provider list only when the test commits its save. */
    beforeEach(() => {
      vi.useFakeTimers();
      stored = {
        reset_revision: 'rev-1',
        llm_providers: JSON.stringify([{ id: 'p-old', type: 'gemini', name: 'Old', baseUrl: '', apiKeyConfigured: true }]),
        llm_models: '[]',
        use_streaming: 'true',
      };
      providerSaves = [];
      commands = [];
      invokeMock.mockImplementation((command: string, args?: unknown) => {
        commands.push(command);
        if (command === 'get_settings') {
          return Promise.resolve(Object.entries(stored).map(([key, value]) => ({ key, value })));
        }
        if (command !== 'save_llm_settings') return Promise.resolve(undefined);
        const changes = changesOf(args);
        const commit = () => {
          applyChanges(stored, changes);
          return toSettings(stored);
        };
        if (!changes.providers) return Promise.resolve(commit());
        return new Promise((resolve, reject) => {
          let settled = false;
          providerSaves.push({
            ...changes.providers!,
            commit: () => {
              if (settled) return;
              settled = true;
              resolve(commit());
            },
            fail: () => reject(new Error('database is locked')),
          });
        });
      });
    });

    afterEach(async () => {
      // The queue outlives a mount; leave no save running or held for the next test.
      resumeAfterResetAll();
      for (let i = 0; i < 5; i += 1) {
        for (const save of providerSaves) save.commit();
        await advance(300);
      }
    });

    const advance = async (ms: number) => {
      await act(async () => {
        await vi.advanceTimersByTimeAsync(ms);
      });
    };
    const open = async () => {
      root = createRoot(container);
      await act(async () => root.render(<LLMSettings />));
      await advance(0);
    };
    const close = async () => {
      await act(async () => root.unmount());
    };
    const toggleStreaming = async () => {
      await act(async () => {
        (container.querySelector('button[role="switch"]') as HTMLButtonElement).click();
      });
    };
    const renameProvider = async (name = 'Renamed') => {
      await act(async () => {
        (providerModalProps as unknown as { onSave: (provider: unknown) => void }).onSave({
          id: 'p-old', type: 'gemini', name, baseUrl: '',
        });
      });
    };
    const addProvider = async () => {
      await act(async () => {
        (providerModalProps as unknown as { onSave: (provider: unknown) => void }).onSave({
          id: 'p-new', type: 'gemini', name: 'New', baseUrl: '', apiKey: 'fake-new-176',
        });
      });
    };
    const settle = async (save: Save, outcome: 'commit' | 'fail' = 'commit') => {
      await act(async () => save[outcome]());
      await advance(0);
    };
    const autosaveStatus = () => container.querySelector('[data-autosave]')?.getAttribute('data-autosave');
    const clickSaveAgain = async () => {
      await act(async () => {
        Array.from(container.querySelectorAll('button'))
          .find((button) => button.textContent === messages.settings.autosave.retry)!.click();
      });
      await advance(0);
    };
    const loads = () => commands.filter((command) => command === 'get_settings').length;
    const storedProviders = () => JSON.parse(stored.llm_providers) as Record<string, unknown>[];
    /** Leaves one save running and a new provider with a key in the save that waits behind it. */
    const closeWithWaitingProvider = async () => {
      await open();
      await renameProvider();
      await advance(300);
      expect(providerSaves).toHaveLength(1);
      await addProvider();
      await close();
      expect(providerSaves).toHaveLength(1);
    };

    it('keeps the new provider and its key that waited for the running save', async () => {
      await closeWithWaitingProvider();

      // Both saves finish within the autosave delay of the reopened screen.
      await open();
      await settle(providerSaves[0]);
      expect(providerSaves[1].changed).toEqual([expect.objectContaining({ id: 'p-new', apiKey: 'fake-new-176' })]);
      await settle(providerSaves[1]);
      await advance(1_000);
      for (const save of providerSaves.slice(2)) await settle(save);

      expect(storedProviders()).toEqual([
        expect.objectContaining({ id: 'p-old' }),
        expect.objectContaining({ id: 'p-new', apiKeyConfigured: true }),
      ]);
      expect(providerSaves).toHaveLength(2);
      expect(container.textContent).toContain('New');

      await toggleStreaming();
      await advance(300);
      expect(stored.use_streaming).toBe('false');
      expect(providerSaves).toHaveLength(2);
    });

    it('stays locked and does not load while a save of the closed screen runs or waits', async () => {
      await closeWithWaitingProvider();
      await open();
      await advance(1_000);
      expect(loads()).toBe(1);
      expect(container.querySelector('button[role="switch"]')).toBeDisabled();

      await settle(providerSaves[0]);
      expect(loads()).toBe(1);
      await settle(providerSaves[1]);
      expect(loads()).toBe(2);
      expect(container.querySelector('button[role="switch"]')).not.toBeDisabled();
    });

    it('sends no setting until the user changes a value', async () => {
      await open();
      await advance(1_000);
      await close();
      await open();
      await advance(1_000);
      expect(commands).not.toContain('save_llm_settings');

      await toggleStreaming();
      await advance(300);
      expect(providerSaves).toHaveLength(0);
      expect(stored.use_streaming).toBe('false');

      // Back to the loaded value, which is no longer the stored one.
      await toggleStreaming();
      await advance(300);
      expect(stored.use_streaming).toBe('true');
    });

    it('stops saving after a stored key changed the provider list', async () => {
      await open();
      await addProvider();
      for (let i = 0; i < 6; i += 1) {
        await advance(300);
        for (const save of providerSaves) save.commit();
      }
      const saveCount = providerSaves.length;
      expect(saveCount).toBe(1);
      await advance(3_000);
      expect(providerSaves).toHaveLength(saveCount);
    });

    it('keeps what another app instance stored after this screen loaded', async () => {
      const other = { id: 'p-other', type: 'gemini', name: 'Other', baseUrl: '', apiKeyConfigured: true };
      await open();
      stored.llm_providers = JSON.stringify([...storedProviders(), other]);
      stored.llm_models = JSON.stringify([{ id: 'm-other', name: 'M', providerId: 'p-other', modelId: 'g' }]);
      stored.active_model_id = 'm-other';

      await toggleStreaming();
      await advance(300);
      for (const save of providerSaves) await settle(save);
      expect(stored.use_streaming).toBe('false');

      await addProvider();
      await advance(300);
      await settle(providerSaves[providerSaves.length - 1]);
      await act(async () => {
        (container.querySelector('button[aria-label="Old 삭제"]') as HTMLButtonElement).click();
      });
      await advance(300);
      await settle(providerSaves[providerSaves.length - 1]);

      expect(storedProviders().map(({ id }) => id)).toEqual(['p-other', 'p-new']);
      expect(stored.llm_models).toContain('m-other');
      expect(stored.active_model_id).toBe('m-other');
      // The saved view also shows them.
      expect(container.textContent).toContain('Other');
    });

    it.each(['provider', 'model'])(
      'leaves the active model and moved models to the backend when a %s is deleted',
      async (deleted) => {
        const model = (id: string, providerId: string) => ({ id, name: id, providerId, modelId: 'g' });
        stored.llm_providers = JSON.stringify([
          ...storedProviders(),
          { id: 'p-keep', type: 'gemini', name: 'Keep', baseUrl: '', apiKeyConfigured: true },
        ]);
        stored.llm_models = JSON.stringify([model('m-1', 'p-old'), model('m-2', 'p-old'), model('m-3', 'p-keep')]);
        stored.active_model_id = 'm-1';
        await open();
        // Another app instance moves m-2 to the other provider and selects it.
        stored.llm_models = JSON.stringify([model('m-1', 'p-old'), model('m-2', 'p-keep'), model('m-3', 'p-keep')]);
        stored.active_model_id = 'm-2';

        await act(async () => {
          (container.querySelector(`button[aria-label="${deleted === 'provider' ? 'Old' : 'm-1'} 삭제"]`) as HTMLButtonElement).click();
        });
        await advance(300);
        for (const save of providerSaves) await settle(save);

        const changes = invokeMock.mock.calls
          .filter(([command]) => command === 'save_llm_settings')
          .map(([, args]) => changesOf(args));
        expect(changes).toEqual([
          deleted === 'provider'
            ? { providers: { changed: [], removedIds: ['p-old'] } }
            : { models: { changed: [], removedIds: ['m-1'] } },
        ]);
        expect(stored.active_model_id).toBe('m-2');
        expect(container.textContent).toContain('m-2');

        // A click on a model is saved as the selection of the user.
        await act(async () => {
          Array.from(container.querySelectorAll('button')).find((button) => button.textContent?.includes('m-3'))!.click();
        });
        await advance(300);
        expect(stored.active_model_id).toBe('m-3');
      },
    );

    const saveModel = async (id: string, providerId: string) => {
      await act(async () => {
        (modelModalProps as unknown as { onSave: (model: unknown) => void }).onSave({
          id, name: id, providerId, modelId: 'g',
        });
      });
    };
    const clickModel = async (id: string) => {
      await act(async () => {
        Array.from(container.querySelectorAll('button')).find((button) => button.textContent?.includes(id))!.click();
      });
    };
    const deleteProvider = async (name: string) => {
      await act(async () => {
        (container.querySelector(`button[aria-label="${name} 삭제"]`) as HTMLButtonElement).click();
      });
    };
    const seedModels = () => {
      stored.llm_providers = JSON.stringify([
        ...storedProviders(),
        { id: 'p-b', type: 'gemini', name: 'Bee', baseUrl: '', apiKeyConfigured: true },
      ]);
      stored.llm_models = JSON.stringify([
        { id: 'm-1', name: 'm-1', providerId: 'p-old', modelId: 'g' },
        { id: 'm-2', name: 'm-2', providerId: 'p-old', modelId: 'g' },
      ]);
      stored.active_model_id = 'm-1';
    };
    const lastChanges = () =>
      changesOf(invokeMock.mock.calls.filter(([command]) => command === 'save_llm_settings').at(-1)![1]);

    it('keeps the selection of a new model while an older save waits', async () => {
      seedModels();
      await open();
      await renameProvider('First');
      await advance(300);
      await renameProvider('Second');
      await advance(300);
      expect(providerSaves).toHaveLength(1);

      // The waiting save starts before the save with the new model is due.
      await saveModel('m-new', 'p-old');
      await clickModel('m-new');
      await settle(providerSaves[0]);
      await settle(providerSaves[1]);
      await advance(300);

      expect(stored.llm_models).toContain('m-new');
      expect(stored.active_model_id).toBe('m-new');
    });

    it('does not send a click on the active model with a later save', async () => {
      seedModels();
      await open();
      await clickModel('m-1');
      await advance(300);
      stored.active_model_id = 'm-2';
      await toggleStreaming();
      await advance(300);
      expect(lastChanges()).toEqual({ useStreaming: false });
      expect(stored.active_model_id).toBe('m-2');
    });

    it('deletes a model that moved to the deleted provider before a save stored the move', async () => {
      seedModels();
      await open();
      await saveModel('m-2', 'p-b');
      await deleteProvider('Bee');
      await advance(300);
      await settle(providerSaves[0]);
      expect(stored.llm_models).not.toContain('m-2');
      expect(container.textContent).not.toContain('m-2');
    });

    it('leaves the models of a deleted provider to the backend when an earlier save runs', async () => {
      seedModels();
      await open();
      await renameProvider();
      await saveModel('m-new', 'p-b');
      await advance(300);
      await deleteProvider('Bee');
      await settle(providerSaves[0]);
      await advance(300);
      expect(lastChanges()).toEqual({ providers: { changed: [], removedIds: ['p-b'] } });
      await settle(providerSaves[1]);
      expect(stored.llm_models).not.toContain('m-new');
    });

    it('does not delete what the view of a running save added when an older save waits', async () => {
      await open();
      await renameProvider();
      await advance(300);
      stored.llm_providers = JSON.stringify([
        ...storedProviders(),
        { id: 'p-other', type: 'gemini', name: 'Other', baseUrl: '', apiKeyConfigured: true },
      ]);
      // Back to the first value, so the screen shows what the running save sent.
      await toggleStreaming();
      await toggleStreaming();
      await advance(300);
      await settle(providerSaves[0]);
      await advance(300);
      for (const save of providerSaves) await settle(save);

      // A deletion followed by an addition would restore the entry without its key.
      expect(providerSaves.flatMap(({ removedIds }) => removedIds)).toEqual([]);
      expect(storedProviders().map(({ id }) => id)).toEqual(['p-old', 'p-other']);
      expect(container.textContent).toContain('Other');
    });

    it('sends a selection once when another edit waits behind its save', async () => {
      seedModels();
      await open();
      await renameProvider();
      await clickModel('m-2');
      await advance(300);
      await toggleStreaming();
      await advance(300);
      await settle(providerSaves[0]);
      expect(lastChanges()).toEqual({ useStreaming: false });
      // The view of the last save is shown, also after a save that ended behind a later edit.
      stored.active_model_id = 'm-1';
      await toggleStreaming();
      await advance(300);
      expect(container.textContent).toContain('Renamed');
      expect(lastChanges()).toEqual({ useStreaming: true });
      expect(stored.active_model_id).toBe('m-1');
    });

    it('deletes a model that the user deleted before its provider, after a failed save', async () => {
      seedModels();
      await open();
      await renameProvider();
      await deleteProvider('m-2');
      await advance(300);
      await settle(providerSaves[0], 'fail');
      // Another app instance moves the model.
      stored.llm_models = stored.llm_models.replace('"id":"m-2","name":"m-2","providerId":"p-old"', '"id":"m-2","name":"m-2","providerId":"p-b"');
      await deleteProvider('Renamed');
      await advance(300);
      await settle(providerSaves[1]);
      expect(stored.llm_models).toBe('[]');
    });

    it('sends the edits of a failed save again, below the later edits', async () => {
      seedModels();
      await open();
      await renameProvider('First');
      await clickModel('m-2');
      await saveModel('m-3', 'p-b');
      await advance(300);
      await renameProvider('Second');
      await deleteProvider('Bee');
      await settle(providerSaves[0], 'fail');
      await advance(300);
      expect(lastChanges()).toEqual({
        providers: { changed: [expect.objectContaining({ id: 'p-old', name: 'Second' })], removedIds: ['p-b'] },
        models: { changed: [], removedIds: ['m-3'] },
        activeModelId: 'm-2',
      });
      await settle(providerSaves[1]);
      expect(stored.active_model_id).toBe('m-2');
    });

    it('shows the view of a save that ended behind an open form after the form closes', async () => {
      seedModels();
      await open();
      await renameProvider();
      await advance(300);
      stored.active_model_id = 'm-2';
      await act(async () => {
        (container.querySelector('button[aria-label="Bee 수정"]') as HTMLButtonElement).click();
      });
      await settle(providerSaves[0]);
      await act(async () => (providerModalProps as unknown as { onClose: () => void }).onClose());

      // The screen shows m-2 as active, so a click on m-1 is a new selection.
      await clickModel('m-1');
      await advance(300);
      expect(stored.active_model_id).toBe('m-1');
    });

    it('keeps the order of added models when a failed save is sent again', async () => {
      await open();
      await renameProvider();
      await saveModel('m-a', 'p-old');
      await advance(300);
      await saveModel('m-b', 'p-old');
      await settle(providerSaves[0], 'fail');
      await advance(300);
      expect(lastChanges().models?.changed.map(({ id }) => id)).toEqual(['m-a', 'm-b']);
    });

    it('keeps an edit made while a save runs', async () => {
      await open();
      await renameProvider();
      await advance(300);
      await toggleStreaming();
      await settle(providerSaves[0]);
      expect(container.querySelector('button[role="switch"]')).toHaveAttribute('aria-checked', 'false');
      await advance(300);
      expect(stored.use_streaming).toBe('false');
      expect(storedProviders()[0]).toMatchObject({ name: 'Renamed' });
      expect(providerSaves).toHaveLength(1);
    });

    it('removes a provider that was added and deleted before a save stored it', async () => {
      await open();
      await addProvider();
      await act(async () => {
        (container.querySelector('button[aria-label="New 삭제"]') as HTMLButtonElement).click();
      });
      await advance(300);
      expect(providerSaves).toHaveLength(1);
      expect(providerSaves[0]).toMatchObject({ changed: [], removedIds: ['p-new'] });
    });

    it('reports a failed save of the closed screen and keeps its edits for a retry', async () => {
      await closeWithWaitingProvider();
      await open();
      await settle(providerSaves[0], 'fail');
      expect(providerSaves).toHaveLength(2);
      useUIStore.setState({ toast: null });
      await settle(providerSaves[1], 'fail');

      expect(useUIStore.getState().toast).toMatchObject({
        type: 'error',
        message: messages.settings.autosave.failedToast,
      });
      expect(loads()).toBe(2);
      expect(container.querySelector('button[role="switch"]')).not.toBeDisabled();
      expect(autosaveStatus()).toBe('failed');
      expect(container.textContent).toContain('Renamed');
      expect(container.textContent).toContain('New');

      await clickSaveAgain();
      expect(autosaveStatus()).toBe('saving');
      expect(providerSaves[2].changed).toEqual([
        expect.objectContaining({ id: 'p-old', name: 'Renamed' }),
        expect.objectContaining({ id: 'p-new', apiKey: 'fake-new-176' }),
      ]);
      await settle(providerSaves[2]);
      expect(autosaveStatus()).toBe('saved');
      expect(storedProviders().map(({ name }) => name)).toEqual(['Renamed', 'New']);
    });

    it('reports a form change as saved only after the save succeeded', async () => {
      await open();
      expect(autosaveStatus()).toBe('idle');
      await renameProvider();
      expect(autosaveStatus()).toBe('dirty');
      await advance(300);
      expect(autosaveStatus()).toBe('saving');
      await settle(providerSaves[0], 'fail');
      expect(autosaveStatus()).toBe('failed');

      await clickSaveAgain();
      await settle(providerSaves[1]);
      expect(autosaveStatus()).toBe('saved');
      expect(storedProviders()[0].name).toBe('Renamed');
    });

    it.each([
      ['a Reset All in another window', { reset_revision: 'rev-2' }],
      ['config.yaml took over', { llm_config_managed: 'true' }],
    ])('drops the unsaved edits after %s', async (_, change) => {
      await open();
      await addProvider();
      await advance(300);
      await settle(providerSaves[0], 'fail');
      await close();
      Object.assign(stored, change);
      await open();
      await advance(1_000);

      expect(container.textContent).not.toContain('New');
      expect(unsavedLlm.edits.isEmpty).toBe(true);
      expect(unsavedLlm.keys.waiting()).toEqual([]);
      expect(providerSaves).toHaveLength(1);
    });

    it('does not show an active model that is not stored', async () => {
      seedModels();
      stored.active_model_id = '';
      await open();
      await clickModel('m-1');
      await advance(300);
      expect(stored.active_model_id).toBe('m-1');
    });

    it('shows a stored key as stored when a later rename failed', async () => {
      await open();
      await addProvider();
      await advance(300);
      await act(async () => {
        (providerModalProps as unknown as { onSave: (provider: unknown) => void }).onSave({
          id: 'p-new', type: 'gemini', name: 'New name', baseUrl: '',
        });
      });
      await settle(providerSaves[0]);
      await advance(300);
      await settle(providerSaves[1], 'fail');
      await close();
      await open();

      const { providers } = modelModalProps as unknown as { providers: Record<string, unknown>[] };
      const shown = providers.find(({ id }) => id === 'p-new')!;
      expect(shown).toMatchObject({ name: 'New name', apiKeyConfigured: true });
      expect(shown).not.toHaveProperty('keyRevision');
    });

    const failLoad = (reason: string) => invokeMock.mockImplementationOnce((command: string) => {
      expect(command).toBe('get_settings');
      return Promise.reject(reason);
    });
    const alertText = () => container.querySelector('[role="alert"]')?.textContent;
    const loadAgainButton = () => Array.from(container.querySelectorAll('button'))
      .find((button) => button.textContent?.includes(messages.settings.load.retry));
    const loadAgain = async () => {
      await act(async () => loadAgainButton()!.click());
      await advance(0);
    };
    const streamingSwitch = () => container.querySelector('button[role="switch"]');

    it('stays locked after a failed load until a retry succeeds', async () => {
      failLoad('config.yaml 파싱 실패');
      await open();
      expect(alertText()).toContain(messages.settings.llm.loadFailed(true));
      expect(alertText()).toContain('config.yaml 파싱 실패');
      expect(streamingSwitch()).toBeDisabled();

      failLoad('database is locked');
      await loadAgain();
      expect(alertText()).toContain(messages.settings.llm.loadFailed(false));
      expect(alertText()).toContain('database is locked');
      expect(streamingSwitch()).toBeDisabled();

      await loadAgain();
      expect(alertText()).toBeUndefined();
      expect(streamingSwitch()).not.toBeDisabled();
      await toggleStreaming();
      await advance(300);
      expect(stored.use_streaming).toBe('false');
      expect(autosaveStatus()).toBe('saved');
    });

    it('starts no second load while a retry runs', async () => {
      failLoad('database is locked');
      await open();
      let finish!: () => void;
      invokeMock.mockImplementationOnce(() => new Promise((resolve) => { finish = () => resolve(toSettings(stored)); }));
      await loadAgain();
      const calls = invokeMock.mock.calls.length;
      expect(loadAgainButton()).toBeDisabled();
      await loadAgain();
      expect(invokeMock.mock.calls).toHaveLength(calls);
      await act(async () => finish());
      expect(streamingSwitch()).not.toBeDisabled();
    });

    it('shows the unsaved edits again after a load retry', async () => {
      await open();
      await renameProvider();
      await advance(300);
      await settle(providerSaves[0], 'fail');
      await close();
      failLoad('database is locked');
      await open();
      await loadAgain();

      expect(container.textContent).toContain('Renamed');
      expect(autosaveStatus()).toBe('failed');
      await clickSaveAgain();
      await settle(providerSaves[1]);
      expect(storedProviders().map(({ name }) => name)).toEqual(['Renamed']);
    });

    it('shows unsaved deletions and selections again after the screen reopens', async () => {
      seedModels();
      await open();
      await clickModel('m-2');
      await deleteProvider('Bee');
      await advance(300);
      await settle(providerSaves[0], 'fail');
      await close();
      await open();

      expect(container.querySelector('button[aria-label="Bee 삭제"]')).toBeNull();
      expect(unsavedLlm.edits.activeModelId).toBe('m-2');
      await clickSaveAgain();
      await settle(providerSaves[1]);
      expect(stored.active_model_id).toBe('m-2');
      expect(storedProviders().map(({ id }) => id)).toEqual(['p-old']);
    });

    it('lets Reset All run while a reopened screen waits, and loads after the held save', async () => {
      await closeWithWaitingProvider();
      await open();
      let drained = false;
      const suspended = suspendForResetAll().then(() => {
        drained = true;
      });
      await advance(0);
      expect(drained).toBe(false);

      await settle(providerSaves[0]);
      await suspended;
      expect(drained).toBe(true);
      expect(providerSaves).toHaveLength(1);
      expect(loads()).toBe(1);

      // A busy or failed reset releases the held save.
      resumeAfterResetAll();
      await advance(0);
      expect(providerSaves).toHaveLength(2);
      expect(loads()).toBe(1);
      await settle(providerSaves[1]);
      expect(loads()).toBe(2);
      expect(container.textContent).toContain('New');
    });
  });
});
