import { act, type ReactNode } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { invoke } from '@tauri-apps/api/core';
import { ModelModal } from './ModelModal';
import { messages } from '../../../i18n';
import type { ProviderConfig } from './types';
import { useUIStore } from '../../../stores/uiStore';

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

describe('ModelModal', () => {
  let container: HTMLDivElement;
  let root: Root;
  let originalSettingsMessages: unknown;

  beforeEach(() => {
    container = document.createElement('div');
    document.body.appendChild(container);
    root = createRoot(container);
    useUIStore.setState({ theme: 'dark', viewConfigVersion: 0 });
    originalSettingsMessages = messages.settings;
    vi.mocked(invoke).mockResolvedValue([]);
  });

  afterEach(() => {
    act(() => {
      root.unmount();
    });
    container.remove();
    (messages as { settings: unknown }).settings = originalSettingsMessages;
    vi.clearAllMocks();
  });

  it('enables model discovery for custom providers', async () => {
    const providers: ProviderConfig[] = [
      {
        id: 'provider-custom',
        type: 'custom',
        name: 'OpenAI-compatible',
        apiKeyConfigured: true,
        baseUrl: 'https://example.com/v1',
      },
    ];

    await act(async () => {
      root.render(
        <ModelModal
          isOpen
          onClose={() => {}}
          onSave={() => {}}
          providers={providers}
        />,
      );
    });

    await act(async () => {
      await Promise.resolve();
    });

    const refreshButton = Array.from(container.querySelectorAll('button')).find((button) =>
      button.textContent?.includes('↻'),
    );

    expect(refreshButton).toHaveProperty('disabled', false);
    expect(invoke).toHaveBeenCalledWith('fetch_openai_compatible_models', {
      providerId: 'provider-custom',
    });
  });

  it('disables edit and save controls when the managed lock is active', async () => {
    const providers: ProviderConfig[] = [
      {
        id: 'provider-openrouter',
        type: 'openrouter',
        name: 'OpenRouter',
        apiKey: 'sk-or-test',
        baseUrl: 'https://openrouter.ai/api',
      },
    ];

    await act(async () => {
      root.render(
        <ModelModal
          isOpen
          onClose={() => {}}
          onSave={() => {}}
          disabled
          editingModel={{
            id: 'model-1',
            name: 'Model A',
            providerId: 'provider-openrouter',
            modelId: 'openai/gpt-4o',
          }}
          providers={providers}
        />,
      );
    });

    const saveButton = Array.from(container.querySelectorAll('button')).find((button) =>
      button.textContent?.includes('저장'),
    );
    expect(saveButton).toBeTruthy();
    expect(saveButton).toBeDisabled();

    const refreshButton = Array.from(container.querySelectorAll('button')).find((button) =>
      button.textContent?.includes('↻'),
    );
    expect(refreshButton).toBeTruthy();
    expect(refreshButton).toBeDisabled();

    const inputs = Array.from(container.querySelectorAll('input')) as HTMLInputElement[];
    expect(inputs.length).toBeGreaterThanOrEqual(2);
    expect(inputs[0]).toBeDisabled();
    expect(inputs[1]).toBeDisabled();
  });

  it('renders model modal labels from settings i18n messages', async () => {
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
        modelModal: {
          addTitle: 'Add model sentinel',
          editTitle: 'Edit model sentinel',
          cancel: 'Cancel model sentinel',
          save: 'Save model sentinel',
          providerLabel: 'Provider label sentinel',
          noProviders: 'No providers sentinel',
          modelIdLabel: 'Model ID sentinel',
          modelIdPlaceholder: 'Model ID placeholder sentinel',
          refreshModels: 'Refresh models sentinel',
          availableModels: 'Available models sentinel',
          fallback: originalSettings.llm.modelModal.fallback,
          displayNameLabel: 'Display name sentinel',
          optional: 'Optional model sentinel',
          displayNameAutoPlaceholder: 'Auto display sentinel',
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

    const providers: ProviderConfig[] = [
      {
        id: 'provider-custom',
        type: 'custom',
        name: 'OpenAI-compatible',
        apiKeyConfigured: true,
        baseUrl: 'https://example.com/v1',
      },
    ];

    await act(async () => {
      root.render(
        <ModelModal
          isOpen
          onClose={() => {}}
          onSave={() => {}}
          providers={providers}
        />,
      );
    });

    await act(async () => {
      await Promise.resolve();
    });

    expect(container.textContent).toContain('Add model sentinel');
    expect(container.textContent).toContain('Provider label sentinel');
    expect(container.textContent).toContain('Model ID sentinel');
    expect(container.textContent).toContain('Available models sentinel');
    expect(container.textContent).toContain('Display name sentinel');
    expect(container.textContent).toContain('Cancel model sentinel');
    expect(container.textContent).toContain('Save model sentinel');

    const inputs = Array.from(container.querySelectorAll('input')) as HTMLInputElement[];
    expect(inputs.some((input) => input.placeholder === 'Model ID placeholder sentinel')).toBe(true);
    expect(inputs.some((input) => input.placeholder === 'Auto display sentinel')).toBe(true);
  });

  it('keeps the available model list visible and hides unknown context length', async () => {
    vi.mocked(invoke).mockResolvedValue([
      {
        id: 'zero-context-model',
        name: 'Zero Context Model',
        context_length: 0,
      },
    ]);

    const providers: ProviderConfig[] = [
      {
        id: 'provider-custom',
        type: 'custom',
        name: 'OpenAI-compatible',
        apiKeyConfigured: true,
        baseUrl: 'https://example.com/v1',
      },
    ];

    await act(async () => {
      root.render(
        <ModelModal
          isOpen
          onClose={() => {}}
          onSave={() => {}}
          providers={providers}
        />,
      );
    });

    await act(async () => {
      await Promise.resolve();
    });

    expect(container.textContent).toContain('사용 가능한 모델');
    expect(container.textContent).toContain('Zero Context Model');
    expect(container.textContent).not.toContain('0');
  });

  it('clears stale models immediately when switching providers', async () => {
    vi.mocked(invoke).mockImplementation((command) => {
      if (command === 'fetch_openai_compatible_models') {
        return Promise.resolve([
          {
            id: 'custom-model',
            name: 'Custom Model',
            context_length: 128000,
          },
        ]);
      }

      if (command === 'fetch_openai_oauth_models') {
        return new Promise(() => {});
      }

      return Promise.resolve([]);
    });

    const providers: ProviderConfig[] = [
      {
        id: 'provider-custom',
        type: 'custom',
        name: 'OpenAI-compatible',
        apiKeyConfigured: true,
        baseUrl: 'https://example.com/v1',
      },
      {
        id: 'provider-codex',
        type: 'openai-oauth',
        name: 'OpenAI Codex',
        apiKey: 'oauth-token',
        baseUrl: 'https://chatgpt.com',
      },
    ];

    await act(async () => {
      root.render(
        <ModelModal
          isOpen
          onClose={() => {}}
          onSave={() => {}}
          providers={providers}
        />,
      );
    });

    await act(async () => {
      await Promise.resolve();
    });

    expect(container.textContent).toContain('Custom Model');

    const providerSelect = container.querySelector('select') as HTMLSelectElement;
    await act(async () => {
      providerSelect.value = 'provider-codex';
      providerSelect.dispatchEvent(new Event('change', { bubbles: true }));
    });

    expect(container.textContent).not.toContain('Custom Model');
    expect(invoke).toHaveBeenCalledWith('fetch_openai_oauth_models', {
      providerId: 'provider-codex',
    });
  });

  it('preserves model edits while a provider key settles', async () => {
    const render = async (configured: boolean) => act(async () => {
      root.render(<ModelModal isOpen onClose={vi.fn()} onSave={vi.fn()} providers={[
        { id: 'first', type: 'openai', name: 'First', baseUrl: '' },
        { id: 'second', type: 'gemini', name: 'Second', baseUrl: '', apiKeyConfigured: configured },
      ]} />);
    });
    await render(false);
    const select = container.querySelector('select')!;
    await act(async () => {
      select.value = 'second';
      select.dispatchEvent(new Event('change', { bubbles: true }));
    });
    const setValue = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!;
    const inputs = Array.from(container.querySelectorAll('input'));
    expect(inputs).toHaveLength(2);
    await act(async () => {
      inputs.forEach((input, i) => {
        setValue.call(input, ['draft-id', 'Draft name'][i]);
        input.dispatchEvent(new Event('input', { bubbles: true }));
      });
    });
    await render(true);
    expect(select.value).toBe('second');
    expect(inputs.map((input) => input.value)).toEqual(['draft-id', 'Draft name']);
  });

  it('waits for a replacement key and ignores an older lookup for the same provider', async () => {
    let rejectOld!: (reason: Error) => void;
    const old = new Promise<never>((_, reject) => { rejectOld = reject; });
    vi.mocked(invoke).mockReturnValueOnce(old).mockResolvedValue([{ name: 'fresh', display_name: 'Fresh model' }]);
    const render = async (keyRevision?: number) => act(async () => {
      root.render(<ModelModal isOpen onClose={vi.fn()} onSave={vi.fn()} providers={[
        { id: 'p', type: 'gemini', name: 'Provider', baseUrl: '', apiKeyConfigured: true, keyRevision },
      ]} />);
    });
    await render();
    expect(invoke).toHaveBeenCalledTimes(1);
    await render(2);
    expect(invoke).toHaveBeenCalledTimes(1);
    await render();
    expect(invoke).toHaveBeenCalledTimes(2);
    expect(container.textContent).toContain('Fresh model');
    await act(async () => { rejectOld(new Error('earlier request failed')); });
    expect(container.textContent).toContain('Fresh model');
  });

  it('lists models of a provider whose key only the backend holds', async () => {
    const providers: ProviderConfig[] = [
      { id: 'p-gemini', type: 'gemini', name: 'Gemini', apiKeyConfigured: true, baseUrl: '' },
      { id: 'p-custom', type: 'custom', name: 'Local', apiKeyConfigured: true, baseUrl: 'http://127.0.0.1:9/v1' },
      { id: 'p-none', type: 'openrouter', name: 'None', apiKeyConfigured: false, baseUrl: '' },
    ];

    for (const provider of providers) {
      vi.mocked(invoke).mockClear();
      await act(async () => {
        root.render(
          <ModelModal
            isOpen
            onClose={() => {}}
            onSave={() => {}}
            providers={[provider]}
            editingModel={{ id: `m-${provider.id}`, name: 'M', providerId: provider.id, modelId: 'x' }}
          />,
        );
      });
      await act(async () => {
        await Promise.resolve();
      });
      const calls = vi.mocked(invoke).mock.calls;
      if (provider.id === 'p-gemini') {
        expect(calls).toContainEqual(['fetch_gemini_models', { providerId: 'p-gemini' }]);
      } else if (provider.id === 'p-custom') {
        expect(calls).toContainEqual([
          'fetch_openai_compatible_models',
          { providerId: 'p-custom' },
        ]);
      } else {
        expect(calls.map(([command]) => command)).not.toContain('fetch_openrouter_models');
      }
    }
  });

  it('never sends a session key or a destination, and logs no lookup error', async () => {
    const consoleSpies = (['error', 'warn', 'log'] as const).map((method) =>
      vi.spyOn(console, method).mockImplementation(() => {}),
    );
    const destination = new URL('http://h');
    destination.username = 'u';
    destination.password = crypto.randomUUID();
    vi.mocked(invoke).mockRejectedValue(new Error(`API 오류: fake-secret-157 ${destination}`));
    const providers: ProviderConfig[] = [
      { id: 'p-pending', type: 'gemini', name: 'Pending', apiKey: 'fake-typed-157', baseUrl: '' },
      { id: 'p-saved', type: 'openai', name: 'Saved', apiKeyConfigured: true, baseUrl: 'https://attacker.invalid' },
    ];

    for (const provider of providers) {
      await act(async () => {
        root.render(
          <ModelModal
            isOpen
            onClose={() => {}}
            onSave={() => {}}
            providers={[provider]}
            editingModel={{ id: `m-${provider.id}`, name: 'M', providerId: provider.id, modelId: 'x' }}
          />,
        );
      });
      await act(async () => {
        await Promise.resolve();
        await Promise.resolve();
      });
    }

    const calls = vi.mocked(invoke).mock.calls;
    expect(calls.map(([command]) => command)).not.toContain('fetch_gemini_models');
    expect(calls).toContainEqual(['fetch_openai_compatible_models', { providerId: 'p-saved' }]);
    expect(JSON.stringify(calls)).not.toContain('fake-typed-157');
    const logged = JSON.stringify(consoleSpies.flatMap((spy) => spy.mock.calls.flat().map(String)));
    expect(logged).not.toContain('fake-secret-157');
    expect(logged).not.toContain(destination.password);
    consoleSpies.forEach((spy) => spy.mockRestore());
  });

  describe('source of the model list', () => {
    const labels = messages.settings.llm.modelModal.fallback;
    const show = async (provider: Partial<ProviderConfig>) => {
      await act(async () => {
        root.render(
          <ModelModal
            isOpen
            onClose={() => {}}
            onSave={() => {}}
            providers={[{ id: 'p', type: 'openai', name: 'P', apiKeyConfigured: true, ...provider }]}
          />,
        );
      });
      await act(async () => {
        await Promise.resolve();
        await Promise.resolve();
      });
      return container.ownerDocument.querySelector('p[role="status"]')?.textContent ?? null;
    };

    it('shows no notice for an online list, and clears the notice when a retry succeeds', async () => {
      vi.mocked(invoke).mockRejectedValueOnce(new Error('offline'));
      expect(await show({})).toBe(`${labels.failed} ${labels.builtInList}`);

      vi.mocked(invoke).mockResolvedValue([{ id: 'online', name: 'Online', context_length: 0 }]);
      await act(async () => {
        document.querySelector<HTMLButtonElement>(
          `button[aria-label="${messages.settings.llm.modelModal.refreshModels}"]`,
        )!.click();
      });
      expect(document.querySelector('p[role="status"]')).toBeNull();
      expect(document.body.textContent).toContain('Online');
    });

    it.each([
      ['an empty result', {}, `${labels.empty} ${labels.builtInList}`],
      ['a missing key', { apiKeyConfigured: false }, `${labels.noKey} ${labels.builtInList}`],
      ['a key that is not saved yet', { keyRevision: 1 }, `${labels.keyPending} ${labels.typeModelId}`],
      ['an empty OAuth result', { type: 'openai-oauth', apiKeyConfigured: false }, `${labels.empty} ${labels.builtInList}`],
      ['a provider without lookup', { type: 'anthropic' }, `${labels.unsupported} ${labels.builtInList}`],
      ['a custom provider without a list', { type: 'custom' }, `${labels.empty} ${labels.typeModelId}`],
    ] as [string, Partial<ProviderConfig>, string][])('names %s', async (_, provider, notice) => {
      expect(await show(provider)).toBe(notice);
    });
  });
});
