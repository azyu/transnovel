import { act, type ReactNode } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { invoke } from '@tauri-apps/api/core';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { ProviderModal } from './ProviderModal';
import { messages } from '../../../i18n';
import { useUIStore } from '../../../stores/uiStore';
import { resumeAfterResetAll, suspendForResetAll } from '../../../utils/resetAllGate';

vi.mock('@tauri-apps/api/core', () => ({
  invoke: vi.fn(),
}));

vi.mock('../../common/Modal', () => ({
  Modal: ({ title, children, footer }: { title?: ReactNode; children: ReactNode; footer?: ReactNode }) => (
    <div>
      <div>{title}</div>
      <div>{children}</div>
      <div>{footer}</div>
    </div>
  ),
}));

const invokeMock = vi.mocked(invoke);

describe('ProviderModal', () => {
  let container: HTMLDivElement;
  let root: Root;
  let originalSettingsMessages: unknown;

  beforeEach(() => {
    container = document.createElement('div');
    document.body.appendChild(container);
    root = createRoot(container);
    useUIStore.setState({ theme: 'dark', viewConfigVersion: 0 });
    originalSettingsMessages = messages.settings;
  });

  afterEach(() => {
    act(() => {
      root.unmount();
    });
    container.remove();
    (messages as { settings: unknown }).settings = originalSettingsMessages;
    vi.clearAllMocks();
  });

  it('shows an oauth configuration error when status lookup fails', async () => {
    invokeMock.mockRejectedValueOnce(new Error('config.yaml 파싱 실패'));

    await act(async () => {
      root.render(
        <ProviderModal
          isOpen
          onClose={() => {}}
          onSave={() => {}}
          editingProvider={{
            id: 'provider-oauth',
            type: 'openai-oauth',
            name: 'ChatGPT',
            apiKey: 'oauth-token',
            baseUrl: '',
          }}
        />,
      );
    });

    await act(async () => {
      await Promise.resolve();
    });

    expect(container.textContent).toContain('설정 오류');
    expect(container.textContent).toContain('config.yaml 파싱 실패');
  });

  it('requires both api key and base url for custom providers', async () => {
    await act(async () => {
      root.render(
        <ProviderModal
          isOpen
          onClose={() => {}}
          onSave={() => {}}
          editingProvider={{
            id: 'provider-custom',
            type: 'custom',
            name: 'OpenAI-compatible',
            apiKey: '',
            baseUrl: 'https://example.com/v1',
          }}
        />,
      );
    });

    let saveButton = Array.from(container.querySelectorAll('button')).find((button) =>
      button.textContent?.includes('저장'),
    );

    expect(saveButton).toBeTruthy();
    expect(saveButton).toHaveProperty('disabled', true);

    await act(async () => {
      root.render(
        <ProviderModal
          isOpen
          onClose={() => {}}
          onSave={() => {}}
          editingProvider={{
            id: 'provider-custom',
            type: 'custom',
            name: 'OpenAI-compatible',
            apiKey: 'sk-test',
            baseUrl: 'https://example.com/v1',
          }}
        />,
      );
    });

    saveButton = Array.from(container.querySelectorAll('button')).find((button) =>
      button.textContent?.includes('저장'),
    );
    expect(saveButton).toHaveProperty('disabled', false);
  });

  it('disables editing and save controls when the managed lock is active', async () => {
    await act(async () => {
      root.render(
        <ProviderModal
          isOpen
          onClose={() => {}}
          onSave={() => {}}
          disabled
          editingProvider={{
            id: 'provider-custom',
            type: 'custom',
            name: 'OpenAI-compatible',
            apiKey: 'sk-test',
            baseUrl: 'https://example.com/v1',
          }}
        />,
      );
    });

    const saveButton = Array.from(container.querySelectorAll('button')).find((button) =>
      button.textContent?.includes('저장'),
    );
    expect(saveButton).toBeTruthy();
    expect(saveButton).toBeDisabled();

    const inputs = Array.from(container.querySelectorAll('input')) as HTMLInputElement[];
    expect(inputs.length).toBeGreaterThanOrEqual(3);
    expect(inputs[0]).toBeDisabled();
    expect(inputs[1]).toBeDisabled();
    expect(inputs[2]).toBeDisabled();
  });

  it('renders provider modal labels from settings i18n messages', async () => {
    const originalSettings = originalSettingsMessages as typeof messages.settings;
    (messages as { settings: unknown }).settings = {
      ...originalSettings,
      llm: {
        providerTypes: {
          gemini: { label: 'Gemini sentinel', apiKeyPlaceholder: 'AIza sentinel', apiKeyHelpText: 'Gemini help sentinel' },
          openrouter: { label: 'OpenRouter sentinel', apiKeyPlaceholder: 'sk-or sentinel', apiKeyHelpText: 'OpenRouter help sentinel' },
          anthropic: { label: 'Anthropic sentinel', apiKeyPlaceholder: 'sk-ant sentinel', apiKeyHelpText: 'Anthropic help sentinel' },
          openai: { label: 'OpenAI sentinel', apiKeyPlaceholder: 'sk sentinel', apiKeyHelpText: 'OpenAI help sentinel' },
          'openai-oauth': { label: 'OAuth sentinel', apiKeyPlaceholder: '', apiKeyHelpText: 'OAuth help sentinel' },
          custom: { label: 'Custom sentinel', apiKeyPlaceholder: 'Custom key sentinel', apiKeyHelpText: 'Custom help sentinel' },
        },
        providerModal: {
          addTitle: 'Add provider modal sentinel',
          editTitle: 'Edit provider modal sentinel',
          cancel: 'Cancel provider sentinel',
          save: 'Save provider sentinel',
          typeLabel: 'Type sentinel',
          nameLabel: 'Name sentinel',
          oauthTitle: 'OAuth title sentinel',
          oauthAuthenticated: (email: string | null) => (email ? `OAuth auth sentinel ${email}` : 'OAuth auth empty sentinel'),
          oauthError: 'OAuth error sentinel',
          reauthenticate: 'Reauth sentinel',
          login: 'Login sentinel',
          oauthDescription: 'OAuth description sentinel',
          apiKeyLabel: 'API key sentinel',
          optional: 'Optional sentinel',
          baseUrlLabel: 'Base URL sentinel',
        },
        providerList: {
          empty: 'Empty provider sentinel',
          noApiKey: '(No key sentinel)',
          oauth: {
            checking: 'Checking sentinel',
            authenticated: (email: string | null) => (email ? `Auth sentinel ${email}` : 'Auth no email sentinel'),
            error: 'OAuth error list sentinel',
            loginRequired: 'Login required sentinel',
          },
          actions: {
            editTitle: 'Edit action sentinel',
            deleteTitle: 'Delete action sentinel',
            editAriaLabel: (name: string) => `${name} edit sentinel`,
            deleteAriaLabel: (name: string) => `${name} delete sentinel`,
          },
          missingProvider: 'Missing provider sentinel',
        },
      },
    };

    await act(async () => {
      root.render(
        <ProviderModal
          isOpen
          onClose={() => {}}
          onSave={() => {}}
          editingProvider={{
            id: 'provider-custom',
            type: 'custom',
            name: 'OpenAI-compatible',
            apiKey: '',
            baseUrl: 'https://example.com/v1',
          }}
        />,
      );
    });

    await act(async () => {
      await Promise.resolve();
    });

    expect(container.textContent).toContain('Edit provider modal sentinel');
    expect(container.textContent).toContain('Name sentinel');
    expect(container.textContent).toContain('API key sentinel');
    expect(container.textContent).toContain('Base URL sentinel');
    expect(container.textContent).toContain('Cancel provider sentinel');
    expect(container.textContent).toContain('Save provider sentinel');

    const inputs = Array.from(container.querySelectorAll('input')) as HTMLInputElement[];
    expect(inputs.some((input) => input.placeholder === 'Custom key sentinel')).toBe(true);
  });
  it('shows a stored oauth sign-in from the backend status without a token in apiKey', async () => {
    invokeMock.mockResolvedValueOnce({ authenticated: true, email: 'user@example.com' });
    const onSave = vi.fn();

    await act(async () => {
      root.render(
        <ProviderModal
          isOpen
          onClose={() => {}}
          onSave={onSave}
          editingProvider={{
            id: 'provider-oauth',
            type: 'openai-oauth',
            name: 'ChatGPT',
            apiKey: '',
            baseUrl: '',
          }}
        />,
      );
    });
    await act(async () => {
      await Promise.resolve();
    });

    expect(invokeMock).toHaveBeenCalledWith('check_openai_oauth_status', { providerId: 'provider-oauth' });
    expect(container.textContent).toContain('user@example.com');
    const saveButton = Array.from(container.querySelectorAll('button')).find((button) =>
      button.textContent?.includes('저장'),
    ) as HTMLButtonElement | undefined;
    expect(saveButton).toHaveProperty('disabled', false);

    await act(async () => {
      saveButton?.click();
    });
    expect(onSave).toHaveBeenCalledWith(expect.objectContaining({ id: 'provider-oauth', apiKey: '' }));
  });

  it('asks for sign-in when the backend has no oauth credentials despite a legacy apiKey', async () => {
    invokeMock.mockResolvedValueOnce({ authenticated: false, email: null });
    const onSave = vi.fn();

    await act(async () => {
      root.render(
        <ProviderModal
          isOpen
          onClose={() => {}}
          onSave={onSave}
          editingProvider={{
            id: 'provider-oauth',
            type: 'openai-oauth',
            name: 'ChatGPT',
            apiKey: 'fake-legacy-access-154',
            baseUrl: '',
          }}
        />,
      );
    });
    await act(async () => {
      await Promise.resolve();
    });

    expect(container.textContent).not.toContain('인증됨');
    const saveButton = Array.from(container.querySelectorAll('button')).find((button) =>
      button.textContent?.includes('저장'),
    ) as HTMLButtonElement | undefined;
    expect(saveButton).toHaveProperty('disabled', true);
  });

  it('shows a new provider sign-in failure and allows a retry before saving', async () => {
    let attempts = 0;
    invokeMock.mockImplementation(async (command: string) => {
      if (command === 'get_settings') return [];
      if (command === 'start_openai_oauth') {
        if (++attempts === 1) throw new Error('Credential store locked');
        return { authenticated: true, email: 'retry@example.com' };
      }
    });
    await act(async () => {
      root.render(<ProviderModal isOpen onClose={() => {}} onSave={() => {}} />);
    });
    await act(async () => {
      const select = container.querySelector('select')!;
      select.value = 'openai-oauth';
      select.dispatchEvent(new Event('change', { bubbles: true }));
    });
    const labels = messages.settings.llm.providerModal;
    const button = (label: string) =>
      [...container.querySelectorAll('button')].find((item) => item.textContent?.trim() === label)!;
    await act(async () => button(labels.login).click());
    expect(container.textContent).toContain('Credential store locked');
    expect(button(labels.save).disabled).toBe(true);
    await act(async () => button(labels.login).click());
    expect(container.textContent).not.toContain('Credential store locked');
    expect(container.textContent).toContain('retry@example.com');
    expect(button(labels.save).disabled).toBe(false);
  });

  it('does not write a failed sign-in error to the console', async () => {
    const consoleError = vi.spyOn(console, 'error').mockImplementation(() => {});
    invokeMock.mockImplementation(async (command: string) => {
      if (command === 'check_openai_oauth_status') return { authenticated: false, email: null };
      if (command === 'get_settings') return [];
      if (command === 'start_openai_oauth') throw new Error('토큰 교환 실패 fake-endpoint-echo-154');
      return undefined;
    });

    await act(async () => {
      root.render(
        <ProviderModal
          isOpen
          onClose={() => {}}
          onSave={() => {}}
          editingProvider={{ id: 'provider-oauth', type: 'openai-oauth', name: 'ChatGPT', apiKey: '', baseUrl: '' }}
        />,
      );
    });
    await act(async () => {
      await Promise.resolve();
    });
    const loginButton = Array.from(container.querySelectorAll('button')).find((button) =>
      button.textContent?.includes('로그인'),
    ) as HTMLButtonElement | undefined;
    expect(loginButton).toBeTruthy();
    await act(async () => {
      loginButton?.click();
    });
    await act(async () => {
      await Promise.resolve();
    });

    expect(invokeMock).toHaveBeenCalledWith('start_openai_oauth', { providerId: 'provider-oauth' });
    expect(JSON.stringify(consoleError.mock.calls.map((call) => call.map(String)))).not.toContain('fake-endpoint-echo-154');
    consoleError.mockRestore();
  });

  it('does not save the provider or start a sign-in while a reset runs', async () => {
    invokeMock.mockImplementation(async (command: string) => {
      if (command === 'check_openai_oauth_status') return { authenticated: false, email: null };
      if (command === 'get_settings') return [];
      return undefined;
    });
    await act(async () => {
      root.render(
        <ProviderModal
          isOpen
          onClose={() => {}}
          onSave={() => {}}
          editingProvider={{ id: 'provider-oauth', type: 'openai-oauth', name: 'ChatGPT', apiKey: '', baseUrl: '' }}
        />,
      );
    });
    await act(async () => {
      await Promise.resolve();
    });
    await suspendForResetAll();
    const loginButton = Array.from(container.querySelectorAll('button')).find((button) =>
      button.textContent?.includes('로그인'),
    ) as HTMLButtonElement | undefined;
    await act(async () => {
      loginButton?.click();
    });
    await act(async () => {
      await Promise.resolve();
    });
    resumeAfterResetAll();

    expect(invokeMock.mock.calls.map(([command]) => command)).not.toContain('set_setting');
    expect(invokeMock.mock.calls.map(([command]) => command)).not.toContain('start_openai_oauth');
    expect(container.textContent).toContain(messages.settings.advanced.resetAllRunning);
  });

  it('does not start the sign-in when a reset begins while the provider is being saved', async () => {
    let finishProviderSave!: () => void;
    invokeMock.mockImplementation(async (command: string) => {
      if (command === 'check_openai_oauth_status') return { authenticated: false, email: null };
      if (command === 'get_settings') return [];
      if (command === 'set_setting') {
        await new Promise<void>((resolve) => {
          finishProviderSave = resolve;
        });
      }
      return undefined;
    });
    await act(async () => {
      root.render(
        <ProviderModal
          isOpen
          onClose={() => {}}
          onSave={() => {}}
          editingProvider={{ id: 'provider-oauth', type: 'openai-oauth', name: 'ChatGPT', apiKey: '', baseUrl: '' }}
        />,
      );
    });
    await act(async () => {
      await Promise.resolve();
    });
    const loginButton = Array.from(container.querySelectorAll('button')).find((button) =>
      button.textContent?.includes('로그인'),
    ) as HTMLButtonElement | undefined;
    await act(async () => {
      loginButton?.click();
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    expect(invokeMock.mock.calls.map(([command]) => command)).toContain('set_setting');

    const suspended = suspendForResetAll();
    await act(async () => {
      finishProviderSave();
      await suspended;
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    resumeAfterResetAll();

    expect(invokeMock.mock.calls.map(([command]) => command)).not.toContain('start_openai_oauth');
    expect(container.textContent).toContain(messages.settings.advanced.resetAllRunning);
  });
});
