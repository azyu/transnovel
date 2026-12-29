import { useCallback, useEffect, useLayoutEffect, useRef, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { ask } from '@tauri-apps/plugin-dialog';
import { Button } from '../common/Button';
import { useUIStore } from '../../stores/uiStore';
import { useTranslationStore } from '../../stores/translationStore';
import { getResetRevision } from '../../utils/resetAllGate';
import { ModelModal } from './llm/ModelModal';
import { ModelList } from './llm/ModelList';
import { ProviderModal } from './llm/ProviderModal';
import { ProviderList } from './llm/ProviderList';
import { PendingEdits } from './llm/pendingEdits';
import { PendingKeys } from './llm/pendingKeys';
import { llmSavesSettled, queueLlmSave } from './llm/saveQueue';
import { sameKeyDestination, type ModelConfig, type ProviderConfig } from './llm/types';
import { getMessages } from '../../i18n';
import { useSettingsMessages } from './useSettingsMessages';

/** Marks the providers whose key a successful save stored as configured, unless edited since. */
function markKeysSaved(current: ProviderConfig[], revisions: Map<string, number>): ProviderConfig[] {
  let changed = false;
  const next = current.map((provider) => {
    if (provider.keyRevision === undefined || revisions.get(provider.id) !== provider.keyRevision) return provider;
    changed = true;
    const configured: ProviderConfig = { ...provider, apiKeyConfigured: true };
    delete configured.keyRevision;
    return configured;
  });
  return changed ? next : current;
}

function parseList<T>(json: string | undefined): T[] {
  if (!json) return [];
  try {
    return JSON.parse(json);
  } catch {
    return [];
  }
}

type SettingsView = { key: string; value: string }[];

const readView = (settings: SettingsView) => {
  const value = (key: string) => settings.find((s) => s.key === key)?.value;
  return {
    providers: parseList<ProviderConfig>(value('llm_providers')),
    models: parseList<ModelConfig>(value('llm_models')),
    activeModelId: value('active_model_id') || null,
    useStreaming: value('use_streaming') !== 'false',
    managed: value('llm_config_managed') === 'true',
    configPath: value('llm_config_path') ?? null,
  };
};

export const LLMSettings: React.FC = () => {
  const isDark = useUIStore((state) => state.theme) === 'dark';
  const showError = useUIStore((state) => state.showError);
  const isTranslating = useTranslationStore((state) => state.isTranslating);
  const settingsMessages = useSettingsMessages();
  const llmMessages = settingsMessages.llm;

  const [isLoaded, setIsLoaded] = useState(false);
  const [resetRevision, setResetRevision] = useState<string>();
  const [loadErrorDetail, setLoadErrorDetail] = useState<string | null>(null);
  const loadError = loadErrorDetail === null
    ? null
    : llmMessages.loadFailed(loadErrorDetail, /config\.yaml/i.test(loadErrorDetail));

  const [providers, setProviders] = useState<ProviderConfig[]>([]);
  const [models, setModels] = useState<ModelConfig[]>([]);
  const [activeModelId, setActiveModelId] = useState<string | null>(null);
  const [useStreaming, setUseStreaming] = useState(true);
  const [llmConfigManaged, setLlmConfigManaged] = useState(false);
  const [llmConfigPath, setLlmConfigPath] = useState<string | null>(null);

  const [modelModalOpen, setModelModalOpen] = useState(false);
  const [editingModel, setEditingModel] = useState<ModelConfig | null>(null);

  const [providerModalOpen, setProviderModalOpen] = useState(false);
  const [editingProviderId, setEditingProviderId] = useState<string | null>(null);
  const editingProvider = providers.find((p) => p.id === editingProviderId) ?? null;
  const isLocked = !isLoaded || llmConfigManaged;

  const [pendingKeys] = useState(() => new PendingKeys());

  const editsRef = useRef(new PendingEdits());
  /** The current list and modal state, for handlers and saves that end after a later render. */
  const shownRef = useRef({ providers, modalOpen: false });
  useLayoutEffect(() => {
    shownRef.current = { providers, modalOpen: providerModalOpen || modelModalOpen };
  }, [providers, providerModalOpen, modelModalOpen]);

  /** The view of the last save, while an open form keeps it off the screen. */
  const heldViewRef = useRef<SettingsView | null>(null);

  const applyView = useCallback((settings: SettingsView) => {
    const view = readView(settings);
    setLlmConfigManaged(view.managed);
    setLlmConfigPath(view.configPath);
    setProviders(view.providers);
    setModels(view.models);
    setActiveModelId(view.activeModelId);
    setUseStreaming(view.useStreaming);
  }, []);

  /** Sends the edits that no other save took. */
  const saveEdits = async () => {
    const edits = editsRef.current;
    if (edits.isEmpty) return;
    editsRef.current = new PendingEdits();
    heldViewRef.current = null;
    // Keys are looked up when the save runs, for the revisions of these edits only.
    const { providers: changedProviders, revisions } = pendingKeys.payload([...edits.providers.changed.values()]);

    let view: SettingsView;
    try {
      view = await invoke<SettingsView>('save_llm_settings', {
        resetRevision,
        changes: {
          ...(!edits.providers.isEmpty && {
            providers: { changed: changedProviders, removedIds: [...edits.providers.removed] },
          }),
          ...(!edits.models.isEmpty && {
            models: { changed: [...edits.models.changed.values()], removedIds: [...edits.models.removed] },
          }),
          ...(edits.activeModelId !== undefined && { activeModelId: edits.activeModelId }),
          ...(edits.useStreaming !== undefined && { useStreaming: edits.useStreaming }),
        },
      });
    } catch (error) {
      // Nothing was stored. The edits and the typed keys stay pending for the next save.
      editsRef.current.addOlder(edits);
      showError(getMessages(useUIStore.getState().language).settings.llm.providers.saveFailed);
      console.error('Failed to save settings:', error);
      return;
    }

    pendingKeys.settle(revisions);
    if (editsRef.current.isEmpty && !shownRef.current.modalOpen) {
      // The view also holds what another app instance changed and what a deletion removed.
      applyView(view);
    } else {
      // A later edit or an open form stays on the screen. The save of a later edit returns a newer view.
      if (editsRef.current.isEmpty) heldViewRef.current = view;
      setProviders((current) => markKeysSaved(current, revisions));
    }
    window.dispatchEvent(new Event('settings-changed'));
  };

  const saveTimerRef = useRef<{ timer: ReturnType<typeof setTimeout>; save: () => Promise<void> } | null>(null);

  /** Saves the recorded edits 300 ms after the last one, or when the screen closes. */
  const scheduleSave = () => {
    if (saveTimerRef.current) clearTimeout(saveTimerRef.current.timer);
    const timer = setTimeout(() => {
      saveTimerRef.current = null;
      queueLlmSave(saveEdits);
    }, 300);
    saveTimerRef.current = { timer, save: saveEdits };
  };
  useEffect(() => {
    return () => {
      const scheduled = saveTimerRef.current;
      if (!scheduled) return;
      clearTimeout(scheduled.timer);
      saveTimerRef.current = null;
      queueLlmSave(scheduled.save);
    };
  }, []);

  useEffect(() => {
    let active = true;
    const loadSettings = async () => {
      try {
        await llmSavesSettled();
        if (!active) return;
        const settings = await invoke<SettingsView>('get_settings');
        if (!active) return;
        setResetRevision(getResetRevision(settings));
        setLoadErrorDetail(null);

        applyView(settings);
        setIsLoaded(true);
      } catch (error) {
        if (!active) return;
        console.error('Failed to load settings:', error);
        const detail = error instanceof Error ? error.message : String(error);
        setLoadErrorDetail(detail);
      }
    };
    loadSettings();
    return () => {
      active = false;
    };
  }, [applyView]);

  const showHeldView = () => {
    const view = heldViewRef.current;
    heldViewRef.current = null;
    if (view && editsRef.current.isEmpty) applyView(view);
  };

  const handleAddProvider = () => {
    setEditingProviderId(null);
    setProviderModalOpen(true);
  };

  const handleEditProvider = (provider: ProviderConfig) => {
    setEditingProviderId(provider.id);
    setProviderModalOpen(true);
  };

  /**
   * Applies a modal save to the current provider list. A key typed in the modal replaces any
   * waiting key; the list keeps only its revision. Without one, the provider keeps its waiting key
   * and configured status while the key destination stays the same; otherwise it has no key.
   */
  const handleSaveProvider = ({ apiKey, ...provider }: ProviderConfig) => {
    const typedKey = apiKey && provider.type !== 'openai-oauth' ? apiKey : undefined;
    const typedRevision = typedKey === undefined ? undefined : pendingKeys.stage(provider.id, typedKey);
    const current = shownRef.current.providers.find((p) => p.id === provider.id);
    const keepsKey = !!current && sameKeyDestination(current, provider);
    const saved: ProviderConfig = { ...provider, apiKeyConfigured: keepsKey && !!current.apiKeyConfigured };
    if (apiKey !== undefined && typedKey === undefined) saved.apiKey = apiKey;
    const keyRevision = typedRevision ?? (keepsKey ? current.keyRevision : undefined);
    if (keyRevision === undefined) {
      pendingKeys.discard(provider.id);
      delete saved.keyRevision;
    } else {
      saved.keyRevision = keyRevision;
    }
    editsRef.current.providers.change(saved);
    setProviders((prev) =>
      prev.some((p) => p.id === saved.id) ? prev.map((p) => (p.id === saved.id ? saved : p)) : [...prev, saved]);
    scheduleSave();
  };

  const handleDeleteProvider = async (id: string) => {
    const associatedModels = models.filter(m => m.providerId === id);
    const confirmed = await ask(llmMessages.providers.deleteConfirm(associatedModels.length), {
      title: llmMessages.providers.deleteTitle,
      kind: 'warning',
    });
    if (!confirmed) return;

    if (providers.find(p => p.id === id)?.type === 'openai-oauth') {
      try {
        await invoke('sign_out_openai_oauth', { providerId: id });
      } catch (error) {
        // Keep the provider so the user can retry once the credential store is available.
        showError(String(error));
        return;
      }
    }

    pendingKeys.discard(id);
    editsRef.current.removeProvider(id);
    setProviders(prev => prev.filter(p => p.id !== id));
    setModels(prev => {
      const remaining = prev.filter(m => m.providerId !== id);
      if (activeModelId && !remaining.find(m => m.id === activeModelId)) {
        setActiveModelId(remaining[0]?.id || null);
      }
      return remaining;
    });
    scheduleSave();
  };

  const handleAddModel = () => {
    setEditingModel(null);
    setModelModalOpen(true);
  };

  const handleEditModel = (model: ModelConfig) => {
    setEditingModel(model);
    setModelModalOpen(true);
  };

  const handleSaveModel = (model: ModelConfig) => {
    editsRef.current.models.change(model);
    scheduleSave();
    setModels(prev => {
      const existing = prev.findIndex(m => m.id === model.id);
      if (existing >= 0) {
        const updated = [...prev];
        updated[existing] = model;
        return updated;
      }
      return [...prev, model];
    });

    if (!activeModelId) {
      setActiveModelId(model.id);
    }
  };

  const handleDeleteModel = async (id: string) => {
    const confirmed = await ask(llmMessages.models.deleteConfirm, {
      title: llmMessages.models.deleteTitle,
      kind: 'warning',
    });
    if (!confirmed) return;

    editsRef.current.models.remove(id);
    scheduleSave();
    setModels(prev => prev.filter(m => m.id !== id));

    if (activeModelId === id) {
      setActiveModelId(models.length > 1 ? models.find(m => m.id !== id)?.id || null : null);
    }
  };

  const handleSelectModel = (id: string) => {
    if (id === activeModelId) return;
    if (isTranslating) {
      showError(llmMessages.models.changeBlockedWhileTranslating);
      return;
    }

    editsRef.current.activeModelId = id;
    scheduleSave();
    setActiveModelId(id);
  };

  const handleToggleStreaming = () => {
    editsRef.current.useStreaming = !useStreaming;
    scheduleSave();
    setUseStreaming(!useStreaming);
  };

  return (
    <div className="space-y-6">
      <div className={`border-b pb-4 ${isDark ? 'border-slate-700' : 'border-slate-200'}`}>
        <h2 className={`text-xl font-semibold ${isDark ? 'text-white' : 'text-slate-900'}`}>{llmMessages.title}</h2>
        <p className={`text-sm mt-1 ${isDark ? 'text-slate-400' : 'text-slate-500'}`}>
          {llmMessages.description}
        </p>
      </div>

      {llmConfigManaged && (
        <div
          className={`rounded-xl border px-4 py-3 text-sm ${
            isDark ? 'border-amber-500/30 bg-amber-500/10 text-amber-200' : 'border-amber-300 bg-amber-50 text-amber-900'
          }`}
        >
          <p className="font-medium">{llmMessages.managed.title}</p>
          <p className="mt-1">
            {llmConfigPath ? (
              <>
                {llmMessages.managed.currentFile(llmConfigPath).replace(llmConfigPath, '')}
                <span className="font-mono">{llmConfigPath}</span>
              </>
            ) : (
              llmMessages.managed.lockedDescription
            )}
          </p>
        </div>
      )}

      {loadError && (
        <div
          className={`rounded-xl border px-4 py-3 text-sm ${
            isDark ? 'border-rose-500/30 bg-rose-500/10 text-rose-200' : 'border-rose-300 bg-rose-50 text-rose-900'
          }`}
        >
          <p className="font-medium">{loadError}</p>
          <p className="mt-1">{llmMessages.lockedByError}</p>
        </div>
      )}

      <div className={`p-6 rounded-xl border ${isDark ? 'bg-slate-800 border-slate-700' : 'bg-white border-slate-200'}`}>
        <div className="flex items-center justify-between mb-4">
          <h3 className={`font-medium ${isDark ? 'text-white' : 'text-slate-900'}`}>{llmMessages.providers.title}</h3>
          <Button size="sm" onClick={handleAddProvider} disabled={isLocked}>
            {llmMessages.providers.add}
          </Button>
        </div>

        <ProviderList
          providers={providers}
          onEdit={handleEditProvider}
          onDelete={handleDeleteProvider}
          disabled={isLocked}
          editing={providerModalOpen}
        />
      </div>

      <div className={`p-6 rounded-xl border ${isDark ? 'bg-slate-800 border-slate-700' : 'bg-white border-slate-200'}`}>
        <div className="flex items-center justify-between mb-4">
          <h3 className={`font-medium ${isDark ? 'text-white' : 'text-slate-900'}`}>{llmMessages.models.title}</h3>
          <Button size="sm" onClick={handleAddModel} disabled={providers.length === 0 || isLocked}>
            {llmMessages.models.add}
          </Button>
        </div>

        <ModelList
          models={models}
          providers={providers}
          activeModelId={activeModelId}
          onSelect={handleSelectModel}
          onEdit={handleEditModel}
          onDelete={handleDeleteModel}
          disabled={isLocked}
        />
      </div>

      <div className={`p-4 rounded-xl border ${isDark ? 'bg-slate-800 border-slate-700' : 'bg-white border-slate-200'}`}>
        <div className="flex items-center justify-between">
          <div>
            <h3 id="llm-streaming-heading" className={`font-medium ${isDark ? 'text-white' : 'text-slate-900'}`}>{llmMessages.streaming.title}</h3>
            <p className={`text-sm ${isDark ? 'text-slate-400' : 'text-slate-500'}`}>
              {llmMessages.streaming.description}
            </p>
          </div>
          <button
            type="button"
            role="switch"
            aria-checked={useStreaming}
            aria-labelledby="llm-streaming-heading"
            disabled={isLocked}
            onClick={handleToggleStreaming}
            className={`relative inline-flex h-6 w-11 shrink-0 rounded-full border-2 border-transparent transition-colors focus:outline-none focus-visible:ring-2 focus-visible:ring-blue-500 focus-visible:ring-offset-2 disabled:cursor-not-allowed disabled:opacity-50 ${
              useStreaming ? 'bg-blue-500' : isDark ? 'bg-slate-600' : 'bg-slate-300'
            }`}
          >
            <span
              className={`pointer-events-none inline-block h-5 w-5 transform rounded-full bg-white shadow transition-transform ${useStreaming ? 'translate-x-5' : 'translate-x-0'
                }`}
            />
          </button>
        </div>
      </div>

      <ProviderModal
        isOpen={providerModalOpen}
        onClose={() => {
          setProviderModalOpen(false);
          showHeldView();
        }}
        onSave={handleSaveProvider}
        editingProvider={editingProvider}
        disabled={isLocked}
      />

      <ModelModal
        isOpen={modelModalOpen}
        onClose={() => {
          setModelModalOpen(false);
          showHeldView();
        }}
        onSave={handleSaveModel}
        editingModel={editingModel}
        providers={providers}
        disabled={isLocked}
      />
    </div>
  );
};
