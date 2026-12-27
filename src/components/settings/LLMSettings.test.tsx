import { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { invoke } from '@tauri-apps/api/core';
import { LLMSettings } from './LLMSettings';
import { messages } from '../../i18n';
import { useTranslationStore } from '../../stores/translationStore';
import { useUIStore } from '../../stores/uiStore';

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

    useUIStore.setState({ theme: 'dark', toast: null });
    useTranslationStore.setState({ isTranslating: false });
    originalSettingsMessages = messages.settings;
  });

  afterEach(() => {
    act(() => {
      root.unmount();
    });
    container.remove();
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

    const setSettingCallsBeforeUnmount = invokeMock.mock.calls.filter(([command]) => command === 'set_setting');
    expect(setSettingCallsBeforeUnmount).toHaveLength(0);

    await act(async () => {
      root.unmount();
    });

    await act(async () => {
      vi.runOnlyPendingTimers();
    });

    const setSettingCallsAfterUnmount = invokeMock.mock.calls.filter(([command]) => command === 'set_setting');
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
        loadFailed: (detail: string, configYamlGuidance: boolean) =>
          `LLM load sentinel ${configYamlGuidance ? 'yaml ' : ''}${detail}`,
        managed: {
          title: 'Managed title sentinel',
          currentFile: (path: string) => `Managed path sentinel: ${path}`,
          lockedDescription: 'Managed locked sentinel',
        },
        lockedByError: 'Locked by error sentinel',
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
        command === 'set_setting'
        && (payload as { key?: string; value?: string } | undefined)?.key === 'active_model_id'
        && (payload as { key?: string; value?: string } | undefined)?.value === 'model-2',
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
});
