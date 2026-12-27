import { useState, useEffect, useId, useRef } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { Button } from '../../common/Button';
import { Input } from '../../common/Input';
import { Modal } from '../../common/Modal';
import { useUIStore } from '../../../stores/uiStore';
import type { ProviderConfig, ProviderType } from './types';
import { PROVIDER_PRESETS, sameKeyDestination } from './types';
import { useSettingsMessages } from '../useSettingsMessages';
import { isResetAllRunning, resetSensitiveInvoke } from '../../../utils/resetAllGate';

interface ProviderDraft {
  id: string;
  oauthDraftId?: number;
}

interface OAuthStatus {
  authenticated: boolean;
  email: string | null;
}

// A remounted modal uses the same callback port. Wait for any earlier listener to close.
let loginRelease = Promise.resolve();
const discardLogin = (draft: ProviderDraft | null) => {
  if (draft?.oauthDraftId === undefined) return;
  const draftId = draft.oauthDraftId;
  delete draft.oauthDraftId;
  const release = invoke<void>('finish_openai_oauth_draft', { draftId, provider: null }).catch(() => {});
  loginRelease = Promise.all([loginRelease, release]).then(() => {});
};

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
  const draftRef = useRef<ProviderDraft | null>(null);
  const isLocked = disabled || saving;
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
    const draft = isOpen ? { id: editingProviderId ?? crypto.randomUUID() } : null;
    draftRef.current = draft;
    queueMicrotask(() => {
      if (draftRef.current !== draft) return;
      setSaving(false);
      setApiKey('');
      setOauthLoading(false);
      setOauthDone(false);
      setOauthEmail(null);
      setOauthStatusError(null);
      if (!draft) return;
      const editingProvider = editingProviderRef.current;
      setProviderType(editingProvider?.type ?? 'gemini');
      setName(editingProvider?.name ?? '');
      setBaseUrl(editingProvider ? (editingProvider.baseUrl ?? '') : PROVIDER_PRESETS.gemini.defaultBaseUrl);
      if (editingProvider?.type === 'openai-oauth') {
        invoke<OAuthStatus>('check_openai_oauth_status', { providerId: draft.id })
          .then((r) => {
            if (draftRef.current !== draft) return;
            setOauthDone(r.authenticated);
            setOauthEmail(r.email ?? null);
          })
          .catch((error) => {
            if (draftRef.current !== draft) return;
            setOauthStatusError(error instanceof Error ? error.message : String(error));
          });
      }
    });

    return () => {
      discardLogin(draftRef.current);
      draftRef.current = null;
    };
  }, [editingProviderId, isOpen]);

  const handleTypeChange = (type: ProviderType) => {
    if (isEditing || isLocked || type === providerType) return;
    discardLogin(draftRef.current);
    draftRef.current = { id: crypto.randomUUID() };
    setProviderType(type);
    setBaseUrl(PROVIDER_PRESETS[type].defaultBaseUrl);
    setName(llmMessages.providerTypes[type].label);
    setApiKey('');
    setOauthLoading(false);
    setOauthDone(false);
    setOauthEmail(null);
    setOauthStatusError(null);
  };

  const handleSave = async () => {
    const draft = draftRef.current;
    if (isLocked || oauthLoading || !draft) return;
    setSaving(true);
    try {
      // Only a key typed now goes out. LLMSettings keeps a pending key and the configured status.
      const keyFields: Pick<ProviderConfig, 'apiKey'> = isOAuth ? { apiKey: '' } : apiKey ? { apiKey } : {};
      const provider: ProviderConfig = {
        id: draft.id,
        type: providerType,
        name: name || providerTypeMessages.label,
        ...(usesStoredAddress ? {} : { baseUrl }),
        ...keyFields,
      };
      if (isOAuth && !isEditing) {
        const draftId = draft.oauthDraftId;
        if (draftId === undefined) return;
        if (isResetAllRunning()) {
          setOauthStatusError(settingsMessages.advanced.resetAllRunning);
          return;
        }
        delete draft.oauthDraftId;
        try {
          await resetSensitiveInvoke('finish_openai_oauth_draft', {
            draftId,
            provider: { id: draft.id, name: provider.name, baseUrl },
          });
        } catch {
          if (draftRef.current !== draft) return;
          // A failed keychain cleanup reserves the old account until Reset All can delete it.
          draft.id = crypto.randomUUID();
          setOauthDone(false);
          setOauthEmail(null);
          setOauthStatusError(llmMessages.providers.saveFailed);
          return;
        }
        if (draftRef.current !== draft) return;
      }
      onSave(provider);
      onClose();
    } finally {
      if (draftRef.current === draft) setSaving(false);
    }
  };

  const handleOAuthLogin = async () => {
    const current = draftRef.current;
    if (!current || isLocked || oauthLoading || !isOAuth) return;
    if (isResetAllRunning()) {
      setOauthStatusError(settingsMessages.advanced.resetAllRunning);
      return;
    }
    // Reauthentication also supersedes a status check for the same provider id.
    discardLogin(current);
    const draft: ProviderDraft = { id: current.id };
    draftRef.current = draft;
    setOauthLoading(true);
    setOauthStatusError(null);
    try {
      if (!isEditing) {
        setOauthDone(false);
        setOauthEmail(null);
      }
      await loginRelease;
      if (draftRef.current !== draft) return;
      if (isResetAllRunning()) {
        setOauthStatusError(settingsMessages.advanced.resetAllRunning);
        return;
      }
      const draftId = await invoke<number>('prepare_openai_oauth_login');
      draft.oauthDraftId = draftId;
      if (draftRef.current !== draft || isResetAllRunning()) {
        discardLogin(draft);
        if (draftRef.current === draft) setOauthStatusError(settingsMessages.advanced.resetAllRunning);
        return;
      }
      const args = { providerId: draft.id, draftId };
      const oauthResult = isEditing
        ? await invoke<OAuthStatus>('start_openai_oauth', args)
        : await invoke<OAuthStatus>('start_openai_oauth_draft', args);
      if (draftRef.current !== draft) return;
      if (isEditing) delete draft.oauthDraftId;
      if (isResetAllRunning()) {
        discardLogin(draft);
        setOauthStatusError(settingsMessages.advanced.resetAllRunning);
        return;
      }
      if (!oauthResult.authenticated) discardLogin(draft);
      setOauthDone(oauthResult.authenticated);
      setOauthEmail(oauthResult.authenticated ? oauthResult.email : null);
    } catch (error) {
      if (draftRef.current !== draft) return;
      discardLogin(draft);
      setOauthStatusError(error instanceof Error ? error.message : String(error));
    } finally {
      if (draftRef.current === draft) setOauthLoading(false);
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
      onClose={() => { if (!saving) onClose(); }}
      title={isEditing ? providerModalMessages.editTitle : providerModalMessages.addTitle}
      footer={
        <>
          <Button variant="secondary" onClick={onClose} disabled={saving}>
            {providerModalMessages.cancel}
          </Button>
          <Button onClick={handleSave} isLoading={saving} disabled={isLocked || oauthLoading || !canSave()}>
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
            onChange={(e) => handleTypeChange(e.target.value as ProviderType)}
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
