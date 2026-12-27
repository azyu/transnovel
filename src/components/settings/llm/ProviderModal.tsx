import { useState, useEffect, useId, useRef } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { Button } from '../../common/Button';
import { Input } from '../../common/Input';
import { Modal } from '../../common/Modal';
import { useUIStore } from '../../../stores/uiStore';
import type { ProviderConfig, ProviderType } from './types';
import { PROVIDER_PRESETS, sameKeyDestination } from './types';
import { useSettingsMessages } from '../useSettingsMessages';
import { getResetRevision, isResetAllRunning, resetSensitiveInvoke } from '../../../utils/resetAllGate';

interface ProviderModalProps {
  isOpen: boolean;
  onClose: () => void;
  onSave: (provider: ProviderConfig) => void;
  editingProvider?: ProviderConfig | null;
  disabled?: boolean;
}

export const ProviderModal: React.FC<ProviderModalProps> = ({
  isOpen,
  onClose,
  onSave,
  editingProvider,
  disabled = false,
}) => {
  const isDark = useUIStore((state) => state.theme) === 'dark';
  const isLocked = disabled;
  const settingsMessages = useSettingsMessages();
  const llmMessages = settingsMessages.llm;
  const providerModalMessages = llmMessages.providerModal;
  
  const [providerType, setProviderType] = useState<ProviderType>('gemini');
  const [name, setName] = useState('');
  const [baseUrl, setBaseUrl] = useState('');
  const [apiKey, setApiKey] = useState('');
  const [saving, setSaving] = useState(false);
  const [oauthLoading, setOauthLoading] = useState(false);
  const [oauthDone, setOauthDone] = useState(false);
  const [oauthEmail, setOauthEmail] = useState<string | null>(null);
  const [oauthStatusError, setOauthStatusError] = useState<string | null>(null);
  const providerIdRef = useRef<string>(crypto.randomUUID());
  const providerTypeId = useId();
  const providerNameId = useId();
  const providerApiKeyId = useId();
  const providerBaseUrlId = useId();

  const preset = PROVIDER_PRESETS[providerType];
  const providerTypeMessages = llmMessages.providerTypes[providerType];
  const isEditing = !!editingProvider;
  const isOAuth = providerType === 'openai-oauth';
  // The backend never sends a stored key. An empty field keeps it while the key would reach the
  // same endpoint; the backend drops it when the type or base URL changes.
  const hasSavedKey =
    !!editingProvider &&
    sameKeyDestination(editingProvider, { type: providerType, baseUrl }) &&
    (!!editingProvider.apiKeyConfigured || editingProvider.keyRevision !== undefined);
  const blankKey = apiKey !== '' && !apiKey.trim();
  const hiddenAddress = editingProvider?.type === providerType && editingProvider.baseUrl === undefined &&
    (providerType === 'openai' || providerType === 'anthropic' || providerType === 'custom');
  const usesStoredAddress = hiddenAddress && !baseUrl.trim();
  const pendingAddress = editingProvider?.type === providerType &&
    editingProvider.keyRevision !== undefined && !!editingProvider.baseUrl &&
    (providerType === 'openai' || providerType === 'anthropic');
  const showAddress = providerType === 'custom' || hiddenAddress || pendingAddress;

  // The parent passes the current provider for the edited id, so a settled save can replace the
  // object while the modal is open. The form is filled once per opened id, from the latest object.
  const editingProviderId = editingProvider?.id ?? null;
  const editingProviderRef = useRef(editingProvider);
  useEffect(() => {
    editingProviderRef.current = editingProvider;
  }, [editingProvider]);

  useEffect(() => {
    let cancelled = false;
    if (!isOpen) {
      // A typed key does not outlive the open modal.
      queueMicrotask(() => {
        if (!cancelled) setApiKey('');
      });
      return () => {
        cancelled = true;
      };
    }

    queueMicrotask(() => {
      if (cancelled) return;
      const editingProvider = editingProviderRef.current;

      if (editingProvider) {
        providerIdRef.current = editingProvider.id;
        setProviderType(editingProvider.type);
        setName(editingProvider.name);
        setBaseUrl(editingProvider.baseUrl ?? '');
        setApiKey('');
        setOauthDone(false);
        if (editingProvider.type === 'openai-oauth') {
          invoke<{ authenticated: boolean; email: string | null }>('check_openai_oauth_status', { providerId: editingProvider.id })
            .then((r) => {
              if (cancelled) return;
              setOauthDone(r.authenticated);
              setOauthEmail(r.email ?? null);
              setOauthStatusError(null);
            })
            .catch((error) => {
              if (cancelled) return;
              setOauthEmail(null);
              setOauthStatusError(error instanceof Error ? error.message : String(error));
            });
        } else {
          setOauthEmail(null);
          setOauthStatusError(null);
        }
      } else {
        providerIdRef.current = crypto.randomUUID();
        setProviderType('gemini');
        setName('');
        setBaseUrl(PROVIDER_PRESETS.gemini.defaultBaseUrl);
        setApiKey('');
        setOauthDone(false);
        setOauthEmail(null);
        setOauthStatusError(null);
      }
    });

    return () => {
      cancelled = true;
    };
  }, [editingProviderId, isOpen]);

  useEffect(() => {
    if (isEditing) return;
    let cancelled = false;

    queueMicrotask(() => {
      if (cancelled) return;
      const newPreset = PROVIDER_PRESETS[providerType];
      setBaseUrl(newPreset.defaultBaseUrl);
      setName(llmMessages.providerTypes[providerType].label);
      setOauthDone(false);
      setOauthEmail(null);
      setOauthStatusError(null);
    });

    return () => {
      cancelled = true;
    };
  }, [providerType, isEditing, llmMessages.providerTypes]);

  const handleSave = async () => {
    if (isLocked) return;
    setSaving(true);
    try {
      // Only a key typed now goes out. LLMSettings keeps a pending key and the configured status.
      const keyFields: Pick<ProviderConfig, 'apiKey'> = isOAuth ? { apiKey: '' } : apiKey ? { apiKey } : {};
      const provider: ProviderConfig = {
        id: providerIdRef.current,
        type: providerType,
        name: name || providerTypeMessages.label,
        ...(usesStoredAddress ? {} : { baseUrl }),
        ...keyFields,
      };
      onSave(provider);
      onClose();
    } finally {
      setSaving(false);
    }
  };

  const upsertProviderInSettings = async (provider: ProviderConfig): Promise<void> => {
    const settings = await invoke<{ key: string; value: string }[]>('get_settings');
    const providersJson = settings.find((s) => s.key === 'llm_providers')?.value ?? '[]';
    const providers = JSON.parse(providersJson) as ProviderConfig[];
    const index = providers.findIndex((p) => p.id === provider.id);

    if (index >= 0) {
      providers[index] = provider;
    } else {
      providers.push(provider);
    }

    await resetSensitiveInvoke('set_setting', {
      resetRevision: getResetRevision(settings),
      key: 'llm_providers',
      value: JSON.stringify(providers),
    });
  };

  const handleOAuthLogin = async () => {
    // A sign-in started during Reset All would store credentials the reset is deleting.
    if (isResetAllRunning()) {
      setOauthStatusError(settingsMessages.advanced.resetAllRunning);
      return;
    }
    setOauthLoading(true);
    try {
      const providerId = providerIdRef.current;
      const provider: ProviderConfig = {
        id: providerId,
        type: 'openai-oauth',
        name: name || llmMessages.providerTypes['openai-oauth'].label,
        baseUrl: baseUrl || preset.defaultBaseUrl,
        apiKey: '',
      };

      try {
        await upsertProviderInSettings(provider);
      } catch {
        // The stored providers stay unchanged; the backend error is not shown.
        setOauthStatusError(
          isResetAllRunning() ? settingsMessages.advanced.resetAllRunning : llmMessages.providers.saveFailed,
        );
        return;
      }
      // A reset can start while the provider is being saved; it then deletes the provider.
      if (isResetAllRunning()) {
        setOauthStatusError(settingsMessages.advanced.resetAllRunning);
        return;
      }

      const oauthResult = await invoke<{ authenticated: boolean; email: string | null }>('start_openai_oauth', {
        providerId,
      });

      if (!oauthResult.authenticated) {
        setOauthDone(false);
        setOauthEmail(null);
        setOauthStatusError(null);
        return;
      }

      setOauthDone(true);
      setOauthEmail(oauthResult.email ?? null);
      setOauthStatusError(null);
    } catch (error) {
      setOauthStatusError(error instanceof Error ? error.message : String(error));
    } finally {
      setOauthLoading(false);
    }
  };

  const openUrl = (url: string) => {
    if (isLocked) return;
    invoke('open_url', { url }).catch(console.error);
  };

  const canSave = () => {
    if (isOAuth) return oauthDone;
    if (blankKey) return false;
    if (preset.apiKeyRequired && !apiKey && !hasSavedKey) return false;
    if (usesStoredAddress) return hasSavedKey && !apiKey;
    if (showAddress && !baseUrl.trim()) return false;
    return true;
  };

  return (
    <Modal
      isOpen={isOpen}
      onClose={onClose}
      title={isEditing ? providerModalMessages.editTitle : providerModalMessages.addTitle}
      footer={
        <>
          <Button variant="secondary" onClick={onClose}>
            {providerModalMessages.cancel}
          </Button>
          <Button onClick={handleSave} isLoading={saving} disabled={isLocked || !canSave()}>
            {providerModalMessages.save}
          </Button>
        </>
      }
    >
      <div className="space-y-4">
        <div>
          <label htmlFor={providerTypeId} className={`block text-sm font-medium mb-2 ${isDark ? 'text-slate-300' : 'text-slate-600'}`}>
            {providerModalMessages.typeLabel}
          </label>
          <select
            id={providerTypeId}
            value={providerType}
            onChange={(e) => setProviderType(e.target.value as ProviderType)}
            disabled={isEditing || isLocked}
            className={`w-full rounded-lg px-3 py-2 text-sm border focus:outline-none focus:border-blue-500 ${
              isDark
                ? 'bg-slate-900 border-slate-700 text-white'
                : 'bg-white border-slate-300 text-slate-900'
            } ${(isEditing || isLocked) ? 'opacity-50 cursor-not-allowed' : ''}`}
          >
            {Object.values(PROVIDER_PRESETS).map((p) => (
              <option key={p.type} value={p.type}>{llmMessages.providerTypes[p.type].label}</option>
            ))}
          </select>
        </div>

        <div>
          <label htmlFor={providerNameId} className={`block text-sm font-medium mb-2 ${isDark ? 'text-slate-300' : 'text-slate-600'}`}>
            {providerModalMessages.nameLabel}
          </label>
          <Input
            id={providerNameId}
            value={name}
            onChange={(e) => setName(e.target.value)}
            placeholder={providerTypeMessages.label}
            disabled={isLocked}
          />
        </div>

        {isOAuth ? (
          <div>
            <p className={`block text-sm font-medium mb-2 ${isDark ? 'text-slate-300' : 'text-slate-600'}`}>
              {providerModalMessages.oauthTitle}
            </p>
            {oauthDone || (isEditing && oauthStatusError) ? (
              <div className="space-y-2">
                <div className="flex items-center gap-3">
                  <span
                    className={`text-sm font-medium ${
                      oauthStatusError
                        ? (isDark ? 'text-rose-400' : 'text-rose-600')
                        : (isDark ? 'text-green-400' : 'text-green-600')
                    }`}
                  >
                    {oauthStatusError ? providerModalMessages.oauthError : providerModalMessages.oauthAuthenticated(oauthEmail)}
                  </span>
                  <Button variant="secondary" size="sm" onClick={handleOAuthLogin} isLoading={oauthLoading} disabled={isLocked}>
                    {providerModalMessages.reauthenticate}
                  </Button>
                </div>
              </div>
            ) : (
              <Button onClick={handleOAuthLogin} isLoading={oauthLoading} className="w-full" disabled={isLocked}>
                {providerModalMessages.login}
              </Button>
            )}
            {oauthStatusError && (
              <p role="alert" className={`text-xs mt-2 ${isDark ? 'text-rose-300' : 'text-rose-700'}`}>
                {oauthStatusError}
              </p>
            )}
            <p className={`text-xs mt-2 ${isDark ? 'text-slate-500' : 'text-slate-400'}`}>
              {providerModalMessages.oauthDescription}
            </p>
          </div>
        ) : (
          <div>
            <label htmlFor={providerApiKeyId} className={`block text-sm font-medium mb-2 ${isDark ? 'text-slate-300' : 'text-slate-600'}`}>
              {providerModalMessages.apiKeyLabel}{' '}
              {!preset.apiKeyRequired && <span className={isDark ? 'text-slate-500' : 'text-slate-400'}>({providerModalMessages.optional})</span>}
            </label>
            {preset.apiKeyHelpUrl && (
              <p className={`text-xs mb-2 ${isDark ? 'text-slate-500' : 'text-slate-400'}`}>
                <button
                  type="button"
                  onClick={() => openUrl(preset.apiKeyHelpUrl!)}
                  disabled={isLocked}
                  className="text-blue-400 hover:underline disabled:cursor-not-allowed disabled:opacity-50"
                >
                  {providerTypeMessages.apiKeyHelpText}
                </button>
              </p>
            )}
            <Input
              id={providerApiKeyId}
              type="password"
              value={apiKey}
              onChange={(e) => setApiKey(e.target.value)}
              placeholder={
                hasSavedKey
                  ? providerModalMessages.apiKeySavedPlaceholder
                  : providerTypeMessages.apiKeyPlaceholder || providerModalMessages.apiKeyLabel
              }
              disabled={isLocked}
            />
          </div>
        )}

        {showAddress && (
          <div>
            <label htmlFor={providerBaseUrlId} className={`block text-sm font-medium mb-2 ${isDark ? 'text-slate-300' : 'text-slate-600'}`}>
              {providerModalMessages.baseUrlLabel}
            </label>
            <Input
              id={providerBaseUrlId}
              value={baseUrl}
              onChange={(e) => setBaseUrl(e.target.value)}
              placeholder={hiddenAddress ? providerModalMessages.baseUrlSavedPlaceholder : preset.defaultBaseUrl || 'https://...'}
              disabled={isLocked}
            />
          </div>
        )}
      </div>
    </Modal>
  );
};
