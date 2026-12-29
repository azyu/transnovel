import { act, type ReactNode } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { invoke } from '@tauri-apps/api/core';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { LLMSettings } from '../LLMSettings';
import { ProviderModal } from './ProviderModal';
import type { ProviderConfig, ProviderType } from './types';
import { messages } from '../../../i18n';
import { useUIStore } from '../../../stores/uiStore';
import { resumeAfterResetAll, suspendForResetAll } from '../../../utils/resetAllGate';

vi.mock('@tauri-apps/api/core', () => ({
  invoke: vi.fn(),
}));

vi.mock('../../common/Modal', () => ({
  Modal: ({ isOpen, title, children, footer }: { isOpen: boolean; title?: ReactNode; children: ReactNode; footer?: ReactNode }) => (
    <div role="dialog" hidden={!isOpen}>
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
    invokeMock.mockReset();
    vi.useRealTimers();
    resumeAfterResetAll();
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
            keyRevision: 1,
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
      if (command === 'prepare_openai_oauth_login') return attempts + 1;
      if (command === 'start_openai_oauth_draft') {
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
      if (command === 'prepare_openai_oauth_login') return 24;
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

    expect(invokeMock).toHaveBeenCalledWith('start_openai_oauth', { providerId: 'provider-oauth', draftId: 24 });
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
    expect(invokeMock.mock.calls.map(([command]) => command)).not.toContain('prepare_openai_oauth_login');
    expect(container.textContent).toContain(messages.settings.advanced.resetAllRunning);
  });

  describe('provider drafts', () => {
    const dialog = () => container.querySelector<HTMLElement>('[role="dialog"]:not([hidden])')!;
    const button = (label: string, scope: ParentNode = dialog()) =>
      Array.from(scope.querySelectorAll('button')).find((element) => element.textContent === label)!;
    const selectType = async (type: ProviderType) => {
      const select = dialog().querySelector('select')!;
      await act(async () => {
        select.value = type;
        select.dispatchEvent(new Event('change', { bubbles: true }));
      });
    };
    const keyInput = () => dialog().querySelector<HTMLInputElement>('input[type="password"]')!;
    const typeInto = async (input: HTMLInputElement, value: string) => {
      await act(async () => {
        Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(input, value);
        input.dispatchEvent(new Event('input', { bubbles: true }));
      });
    };

    it('saves only the new key and discovers models by the new provider id', async () => {
      vi.useFakeTimers();
      const savedProviders = (args: unknown) =>
        (args as { changes: { providers: { changed: ProviderConfig[] } } }).changes.providers.changed;
      invokeMock.mockImplementation(async (command, args) => {
        if (command !== 'save_llm_settings') return [];
        const view = savedProviders(args).map(({ id, type, name }) => ({ id, type, name, apiKeyConfigured: true }));
        return [{ key: 'llm_providers', value: JSON.stringify(view) }];
      });
      await act(async () => root.render(<LLMSettings />));
      const add = (title: string) => {
        const heading = Array.from(container.querySelectorAll('h3')).find((item) => item.textContent === title)!;
        return button('+ 추가', heading.parentElement!);
      };
      await act(async () => add('AI 서비스 제공자').click());
      await typeInto(keyInput(), 'fake-gemini-160');
      expect(button('저장')).toBeEnabled();
      await selectType('openrouter');
      expect(keyInput()).toHaveValue('');
      expect(button('저장')).toBeDisabled();
      await typeInto(keyInput(), 'fake-openrouter-160');
      await act(async () => button('저장').click());
      await act(async () => { await vi.advanceTimersByTimeAsync(300); });

      const save = invokeMock.mock.calls.find(([command]) => command === 'save_llm_settings');
      const providers = savedProviders(save![1]);
      expect(providers).toEqual([expect.objectContaining({ type: 'openrouter', apiKey: 'fake-openrouter-160' })]);
      await act(async () => add('모델').click());
      expect(invokeMock.mock.calls.filter(([command]) => command.startsWith('fetch_'))).toEqual([
        ['fetch_openrouter_models', { providerId: providers[0].id }],
      ]);
      expect(JSON.stringify(invokeMock.mock.calls)).not.toContain('fake-gemini-160');
    });

    const startSignIn = async () => {
      const onSave = vi.fn<(provider: ProviderConfig) => void>();
      const onClose = vi.fn();
      const render = async (isOpen: boolean) => {
        await act(async () => root.render(<ProviderModal isOpen={isOpen} onClose={onClose} onSave={onSave} />));
      };
      let resolve!: () => void;
      let reject!: (error: Error) => void;
      const pending = new Promise<void>((done, fail) => { resolve = done; reject = fail; });
      invokeMock.mockImplementation(async (command) => {
        if (command === 'prepare_openai_oauth_login') return 17;
        if (command === 'start_openai_oauth_draft') {
          await pending;
          return { authenticated: true, email: 'draft@example.com' };
        }
        if (command === 'finish_openai_oauth_draft') return null;
        throw new Error(`Unexpected command ${command}`);
      });
      await render(true);
      await selectType('openai-oauth');
      await act(async () => button('ChatGPT로 로그인').click());
      expect(invokeMock).toHaveBeenCalledWith('start_openai_oauth_draft', {
        providerId: expect.any(String), draftId: 17,
      });
      const { providerId } = invokeMock.mock.calls[1][1] as { providerId: string };
      return {
        render, onSave, onClose, providerId,
        finish: () => act(async () => resolve()),
        fail: () => act(async () => reject(new Error('late sign-in failure'))),
      };
    };

    it('saves only the matching signed-in draft, without sending or receiving a token', async () => {
      const login = await startSignIn();
      await login.finish();
      expect(dialog().textContent).toContain('draft@example.com');
      expect(invokeMock).toHaveBeenCalledTimes(2);
      await typeInto(dialog().querySelector('input')!, 'My account');
      await act(async () => button('저장').click());
      const provider = { id: login.providerId, name: 'My account', baseUrl: 'https://chatgpt.com' };
      expect(invokeMock).toHaveBeenCalledWith('finish_openai_oauth_draft', { draftId: 17, provider });
      expect(login.onSave).toHaveBeenCalledWith({ ...provider, type: 'openai-oauth', apiKey: '' });
      expect(login.onClose).toHaveBeenCalledOnce();
      await login.render(false);
      expect(invokeMock).toHaveBeenCalledTimes(3);
    });

    it.each(['type change', 'reopen'])('discards a late sign-in after %s', async (transition) => {
      const login = await startSignIn();
      if (transition === 'reopen') {
        await login.render(false);
        await login.render(true);
      } else {
        await selectType('openrouter');
      }
      await selectType('openai-oauth');
      expect(invokeMock).toHaveBeenCalledWith('finish_openai_oauth_draft', { draftId: 17, provider: null });
      await login.finish();
      expect(dialog().textContent).not.toContain('draft@example.com');
      expect(button('저장')).toBeDisabled();
      expect(button('ChatGPT로 로그인')).toBeEnabled();
      await selectType('openrouter');
      expect(keyInput()).toHaveValue('');
      await typeInto(keyInput(), 'fake-openrouter-160');
      await act(async () => button('저장').click());
      expect(login.onSave).toHaveBeenCalledWith(expect.objectContaining({
        type: 'openrouter', apiKey: 'fake-openrouter-160', id: expect.not.stringMatching(login.providerId),
      }));
      expect(invokeMock.mock.calls.map(([command]) => command)).toEqual([
        'prepare_openai_oauth_login', 'start_openai_oauth_draft', 'finish_openai_oauth_draft',
      ]);
    });

    it('waits for callback port release before restarting after cancel and reopen', async () => {
      const login = await startSignIn();
      let release!: () => void;
      invokeMock.mockImplementationOnce(() => new Promise<void>((done) => { release = done; }));
      await act(async () => button('취소').click());
      await login.render(false);
      expect(invokeMock).toHaveBeenCalledWith('finish_openai_oauth_draft', { draftId: 17, provider: null });
      await login.render(true);
      await selectType('openai-oauth');
      let resolve!: () => void;
      invokeMock.mockResolvedValueOnce(18).mockImplementationOnce(() => new Promise((done) => {
        resolve = () => done({ authenticated: true, email: 'next@example.com' });
      }));
      const signIn = button('ChatGPT로 로그인');
      await act(async () => signIn.click());
      expect(invokeMock).toHaveBeenCalledTimes(3);
      await act(async () => release());
      expect(invokeMock).toHaveBeenCalledWith('start_openai_oauth_draft', {
        draftId: 18, providerId: expect.not.stringMatching(login.providerId),
      });
      await login.fail();
      expect(dialog().textContent).not.toContain('late sign-in failure');
      expect(signIn).toBeDisabled();
      await act(async () => resolve());
      expect(dialog().textContent).toContain('next@example.com');
      expect(button('저장')).toBeEnabled();
    });

    it('releases a handle returned after closing without starting the browser login', async () => {
      let ready!: () => void;
      invokeMock.mockImplementationOnce(() => new Promise((done) => { ready = () => done(23); }))
        .mockResolvedValue(null);
      const render = async (isOpen: boolean) => {
        await act(async () => root.render(<ProviderModal isOpen={isOpen} onClose={() => {}} onSave={() => {}} />));
      };
      await render(true);
      await selectType('openai-oauth');
      await act(async () => button('ChatGPT로 로그인').click());
      await render(false);
      await act(async () => ready());
      expect(invokeMock.mock.calls).toEqual([
        ['prepare_openai_oauth_login'],
        ['finish_openai_oauth_draft', { draftId: 23, provider: null }],
      ]);
    });

    it.each(['cancel', 'type change'])('discards a successful sign-in on %s', async (transition) => {
      const login = await startSignIn();
      await login.finish();
      expect(button('저장')).toBeEnabled();
      if (transition === 'cancel') {
        await act(async () => button('취소').click());
        expect(login.onClose).toHaveBeenCalledOnce();
        await login.render(false);
      } else {
        await selectType('gemini');
        await selectType('openai-oauth');
        expect(button('저장')).toBeDisabled();
      }
      expect(invokeMock).toHaveBeenCalledWith('finish_openai_oauth_draft', { draftId: 17, provider: null });
      expect(invokeMock).toHaveBeenCalledTimes(3);
      expect(login.onSave).not.toHaveBeenCalled();
    });

    it('shows a localized error and requires another sign-in when a draft save fails', async () => {
      const login = await startSignIn();
      await login.finish();
      invokeMock.mockRejectedValueOnce(new Error('fake-raw-157'));
      await act(async () => button('저장').click());
      expect(dialog().textContent).toContain(messages.settings.llm.providers.saveFailed);
      expect(dialog().textContent).not.toContain('fake-raw-157');
      expect(button('저장')).toBeDisabled();
      expect(button('ChatGPT로 로그인')).toBeEnabled();
      expect(login.onSave).not.toHaveBeenCalled();
      expect(login.onClose).not.toHaveBeenCalled();
      invokeMock.mockResolvedValueOnce(18).mockResolvedValueOnce({ authenticated: true, email: 'retry@example.com' });
      await act(async () => button('ChatGPT로 로그인').click());
      expect(invokeMock).toHaveBeenLastCalledWith('start_openai_oauth_draft', {
        draftId: 18, providerId: expect.not.stringMatching(login.providerId),
      });
      await act(async () => button('저장').click());
      expect(login.onSave).toHaveBeenCalledWith(expect.objectContaining({
        id: expect.not.stringMatching(login.providerId), type: 'openai-oauth',
      }));
    });

    it('cancels a pending reauthentication when another provider opens', async () => {
      let finish!: () => void;
      invokeMock.mockResolvedValueOnce({ authenticated: true, email: 'original@example.com' })
        .mockResolvedValueOnce(30)
        .mockImplementationOnce(() => new Promise((done) => {
          finish = () => done({ authenticated: true, email: 'stale@example.com' });
        }))
        .mockResolvedValueOnce(null)
        .mockResolvedValueOnce({ authenticated: true, email: 'second@example.com' });
      const onSave = vi.fn();
      const render = async (id: string) => {
        const provider = { id, type: 'openai-oauth' as const, name: id, baseUrl: '' };
        await act(async () => root.render(
          <ProviderModal isOpen onClose={() => {}} onSave={onSave} editingProvider={provider} />,
        ));
      };
      await render('original');
      await act(async () => button('재인증').click());
      await render('second');
      expect(invokeMock).toHaveBeenCalledWith('finish_openai_oauth_draft', { draftId: 30, provider: null });
      await act(async () => finish());
      expect(dialog().textContent).toContain('second@example.com');
      expect(dialog().textContent).not.toContain('stale@example.com');
      await act(async () => button('저장').click());
      expect(onSave).toHaveBeenCalledWith(expect.objectContaining({ id: 'second', name: 'second' }));
    });

    it('does not save an authenticated draft during Reset All', async () => {
      const login = await startSignIn();
      await login.finish();
      await suspendForResetAll();
      await act(async () => button('저장').click());
      expect(invokeMock).toHaveBeenCalledTimes(2);
      expect(dialog().textContent).toContain(messages.settings.advanced.resetAllRunning);
      expect(login.onSave).not.toHaveBeenCalled();
    });

    it('locks the matching draft and makes Reset All wait while saving', async () => {
      const login = await startSignIn();
      await login.finish();
      let finishSave!: () => void;
      invokeMock.mockImplementationOnce(() => new Promise<void>((done) => { finishSave = done; }));
      await act(async () => button('저장').click());
      expect(dialog().querySelector('select')).toBeDisabled();
      expect(button('취소')).toBeDisabled();
      expect(button('재인증')).toBeDisabled();
      let settled = false;
      const suspended = suspendForResetAll().then(() => { settled = true; });
      await act(async () => { await Promise.resolve(); });
      expect(settled).toBe(false);
      await act(async () => {
        finishSave();
        await suspended;
      });
      expect(login.onSave).toHaveBeenCalledWith(expect.objectContaining({ id: login.providerId }));
      expect(login.onClose).toHaveBeenCalledOnce();
    });

    it('keeps the provider and the edited name when an earlier status check arrives after reauthentication', async () => {
      let finishStatus!: () => void;
      invokeMock.mockImplementationOnce(() => new Promise((done) => {
        finishStatus = () => done({ authenticated: false, email: null });
      })).mockResolvedValueOnce(19).mockResolvedValueOnce({ authenticated: true, email: 'active@example.com' });
      const onSave = vi.fn();
      const provider = { id: 'existing', type: 'openai-oauth' as const, name: 'ChatGPT', baseUrl: '' };
      await act(async () => root.render(
        <ProviderModal isOpen onClose={() => {}} onSave={onSave} editingProvider={provider} />,
      ));
      expect(dialog().querySelector('select')).toBeDisabled();
      await typeInto(dialog().querySelector('input')!, 'Renamed');
      await act(async () => button('ChatGPT로 로그인').click());
      await act(async () => finishStatus());
      expect(invokeMock.mock.calls).toEqual([
        ['check_openai_oauth_status', { providerId: 'existing' }],
        ['prepare_openai_oauth_login'],
        ['start_openai_oauth', { providerId: 'existing', draftId: 19 }],
      ]);
      expect(dialog().textContent).toContain('active@example.com');
      await act(async () => button('저장').click());
      expect(onSave).toHaveBeenCalledWith({ ...provider, name: 'Renamed', apiKey: '' });
    });
  });

  describe('a provider whose key the backend holds', () => {
    const savedProvider = {
      id: 'p-saved',
      type: 'gemini' as const,
      name: 'Saved Gemini',
      apiKeyConfigured: true,
      baseUrl: 'https://generativelanguage.googleapis.com',
    };

    const renderSaved = async (onSave: (provider: unknown) => void) => {
      await act(async () => {
        root.render(
          <ProviderModal isOpen onClose={() => {}} onSave={onSave} editingProvider={savedProvider} />,
        );
      });
      await act(async () => {
        await Promise.resolve();
      });
    };
    const keyInput = () => container.querySelector('input[type="password"]') as HTMLInputElement;
    const saveButton = () =>
      Array.from(container.querySelectorAll('button')).find((button) => button.textContent?.includes('저장'));

    it('allows renaming a stored OpenAI provider without an explicit base URL', async () => {
      const onSave = vi.fn();
      const provider = { id: 'openai', type: 'openai' as const, name: 'Old', apiKeyConfigured: true };
      await act(async () => {
        root.render(<ProviderModal isOpen onClose={vi.fn()} onSave={onSave} editingProvider={provider} />);
      });
      const input = container.querySelector('input:not([type="password"])')!;
      await act(async () => {
        Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(input, 'Renamed');
        input.dispatchEvent(new Event('input', { bubbles: true }));
      });
      await act(async () => { saveButton()!.click(); });
      expect(onSave).toHaveBeenCalledWith(expect.objectContaining({ name: 'Renamed' }));
      expect(onSave.mock.calls[0][0]).not.toHaveProperty('apiKey');
    });

    it('keeps the saved key when the key field stays empty', async () => {
      const onSave = vi.fn();
      await renderSaved(onSave);

      expect(keyInput().value).toBe('');
      expect(keyInput().placeholder).toBe(messages.settings.llm.providerModal.apiKeySavedPlaceholder);
      expect(saveButton()).toHaveProperty('disabled', false);

      await act(async () => {
        saveButton()!.click();
      });

      expect(onSave).toHaveBeenCalledTimes(1);
      const saved = onSave.mock.calls[0][0];
      expect(saved).toMatchObject({ id: 'p-saved', type: 'gemini', name: 'Saved Gemini' });
      expect(saved.apiKey).toBeUndefined();
      expect(invokeMock).not.toHaveBeenCalled();
    });

    it('sends a newly typed key once', async () => {
      const onSave = vi.fn();
      await renderSaved(onSave);

      await act(async () => {
        const setValue = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!;
        setValue.call(keyInput(), 'fake-new-key-157');
        keyInput().dispatchEvent(new Event('input', { bubbles: true }));
      });
      await act(async () => {
        saveButton()!.click();
      });

      expect(onSave.mock.calls[0][0]).toMatchObject({ apiKey: 'fake-new-key-157' });
    });

    const typeInto = async (input: HTMLInputElement, value: string) => {
      await act(async () => {
        const setValue = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!;
        setValue.call(input, value);
        input.dispatchEvent(new Event('input', { bubbles: true }));
      });
    };

    it('does not accept a key of only spaces', async () => {
      const onSave = vi.fn();
      await renderSaved(onSave);
      await typeInto(keyInput(), '   ');
      expect(saveButton()).toHaveProperty('disabled', true);
    });

    it('requires a replacement address before rotating a key tied to a hidden URL', async () => {
      const onSave = vi.fn();
      const provider = { id: 'p', type: 'openai' as const, name: 'P', apiKeyConfigured: true };
      await act(async () => {
        root.render(<ProviderModal isOpen onClose={vi.fn()} onSave={onSave} editingProvider={provider} />);
      });
      await typeInto(keyInput(), 'fake-new-key-157');
      expect(saveButton()).toBeDisabled();
      const address = Array.from(container.querySelectorAll('input')).find(
        (input) => input.placeholder === messages.settings.llm.providerModal.baseUrlSavedPlaceholder,
      )!;
      await typeInto(address, 'https://example.test/v1');
      await act(async () => { saveButton()!.click(); });
      expect(onSave).toHaveBeenCalledWith(expect.objectContaining({
        id: 'p', apiKey: 'fake-new-key-157', baseUrl: 'https://example.test/v1',
      }));
    });

    it('keeps an unsaved replacement address editable after a failed key rotation', async () => {
      const onSave = vi.fn();
      const provider = {
        id: 'p', type: 'openai' as const, name: 'P', keyRevision: 1,
        baseUrl: 'https://example.test/fake-old-key',
      };
      await act(async () => {
        root.render(<ProviderModal isOpen onClose={vi.fn()} onSave={onSave} editingProvider={provider} />);
      });
      const address = Array.from(container.querySelectorAll('input')).find((input) => input.value === provider.baseUrl);
      expect(address).toBeDefined();
      await typeInto(address!, 'https://example.test/v1');
      await typeInto(keyInput(), 'fake-new-key-157');
      await act(async () => { saveButton()!.click(); });
      expect(onSave).toHaveBeenCalledWith(expect.objectContaining({
        apiKey: 'fake-new-key-157', baseUrl: 'https://example.test/v1',
      }));
    });

    it('asks for a new key when the key destination changes', async () => {
      const onSave = vi.fn();
      const savedCustom = {
        id: 'p-custom',
        type: 'custom' as const,
        name: 'Local',
        apiKeyConfigured: true,
        baseUrl: 'http://127.0.0.1:9/v1',
      };
      await act(async () => {
        root.render(<ProviderModal isOpen onClose={() => {}} onSave={onSave} editingProvider={savedCustom} />);
      });
      await act(async () => {
        await Promise.resolve();
      });
      const baseUrlInput = Array.from(container.querySelectorAll('input')).find(
        (input) => input.value === 'http://127.0.0.1:9/v1',
      ) as HTMLInputElement;

      await typeInto(baseUrlInput, 'http://127.0.0.1:9/v1/');
      expect(saveButton()).toHaveProperty('disabled', false);
      await typeInto(baseUrlInput, 'http://attacker.invalid/v1');
      expect(saveButton()).toHaveProperty('disabled', true);
      expect(keyInput().placeholder).not.toBe(messages.settings.llm.providerModal.apiKeySavedPlaceholder);

      await typeInto(keyInput(), 'fake-new-key-157');
      await act(async () => {
        saveButton()!.click();
      });
      expect(onSave.mock.calls[0][0]).toMatchObject({
        baseUrl: 'http://attacker.invalid/v1',
        apiKey: 'fake-new-key-157',
      });
    });

    const nameInput = () =>
      Array.from(container.querySelectorAll('input')).find((input) => input.type !== 'password' && input.value !== '' && !input.value.startsWith('http')) as HTMLInputElement;
    const flushMicrotasks = async () => {
      await act(async () => {
        await Promise.resolve();
      });
    };

    it('clears a typed key when the modal closes', async () => {
      const render = async (isOpen: boolean) => {
        await act(async () => {
          root.render(
            <ProviderModal isOpen={isOpen} onClose={() => {}} onSave={() => {}} editingProvider={savedProvider} />,
          );
        });
        await flushMicrotasks();
      };
      await render(true);
      await typeInto(keyInput(), 'fake-closed-157');

      await render(false);

      expect(keyInput().value).toBe('');
      expect(container.innerHTML).not.toContain('fake-closed-157');
    });

    it('does not send a key it did not receive from the input', async () => {
      const onSave = vi.fn();
      await act(async () => {
        root.render(
          <ProviderModal
            isOpen
            onClose={() => {}}
            onSave={onSave}
            editingProvider={{ ...savedProvider, keyRevision: 1 }}
          />,
        );
      });
      await flushMicrotasks();
      await act(async () => {
        saveButton()!.click();
      });
      expect(onSave.mock.calls[0][0]).not.toHaveProperty('apiKey');
    });

    it('keeps the edit when the provider is refreshed by id while open', async () => {
      const render = async (provider: typeof savedProvider & { keyRevision?: number }) => {
        await act(async () => {
          root.render(<ProviderModal isOpen onClose={() => {}} onSave={() => {}} editingProvider={provider} />);
        });
        await flushMicrotasks();
      };
      await render({ ...savedProvider, apiKeyConfigured: false, keyRevision: 1 });
      await typeInto(nameInput(), 'Renamed');
      await typeInto(keyInput(), 'fake-typed-157');

      // A save settled meanwhile: the same provider comes back configured, without the pending key.
      await render({ ...savedProvider });

      expect(nameInput().value).toBe('Renamed');
      expect(keyInput().value).toBe('fake-typed-157');
    });
  });
});
