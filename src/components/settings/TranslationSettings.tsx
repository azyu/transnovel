import { useEffect, useId, useRef, useState } from 'react';
import { ask } from '@tauri-apps/plugin-dialog';
import { Button } from '../common/Button';
import { Toggle } from '../common/Toggle';
import { useUIStore } from '../../stores/uiStore';
import { useTranslationStore } from '../../stores/translationStore';
import { getResetRevision } from '../../utils/resetAllGate';
import { AutosaveStatus } from './AutosaveStatus';
import { translationDraft } from './settingsDraft';
import { useSettingsMessages } from './useSettingsMessages';

export const TranslationSettings: React.FC = () => {
  const [isLoaded, setIsLoaded] = useState(false);
  const [resetRevision, setResetRevision] = useState<string>();
  const [systemPrompt, setSystemPrompt] = useState('');
  const [translationNote, setTranslationNote] = useState('');
  const [substitutions, setSubstitutions] = useState('');
  const [autoProperNounDictionaryEnabled, setAutoProperNounDictionaryEnabled] = useState(true);
  const [storedPrefetchEnabled, setStoredPrefetchEnabled] = useState(false);
  const prefetchChoice = useTranslationStore((state) => state.prefetchChoice);
  const prefetchUnsaved = useTranslationStore((state) => state.prefetchUnsaved);
  const choosePrefetch = useTranslationStore((state) => state.choosePrefetch);
  const systemPromptId = useId();
  const translationNoteId = useId();
  const substitutionsId = useId();
  const isDark = useUIStore((state) => state.theme) === 'dark';
  const settingsMessages = useSettingsMessages();
  const translationMessages = settingsMessages.translation;

  /** For handlers that end after a later render. */
  const isLoadedRef = useRef(false);
  /** Edits made before the load ended. A stored value replaces them on the screen. */
  const earlyEditsRef = useRef(new Map<string, string>());

  useEffect(() => {
    let active = true;
    const loadSettings = async () => {
      try {
        const settings = await translationDraft.load();
        if (!active) return;
        setResetRevision(getResetRevision(settings));
        const promptSetting = settings.find(s => s.key === 'system_prompt');
        const noteSetting = settings.find(s => s.key === 'translation_note');
        const subSetting = settings.find(s => s.key === 'substitutions');
        const autoProperNounDictionarySetting = settings.find(
          s => s.key === 'auto_proper_noun_dictionary_enabled',
        );

        if (promptSetting) setSystemPrompt(promptSetting.value);
        if (noteSetting) setTranslationNote(noteSetting.value);
        if (subSetting) setSubstitutions(subSetting.value);
        if (autoProperNounDictionarySetting) {
          setAutoProperNounDictionaryEnabled(autoProperNounDictionarySetting.value !== 'false');
        }
        setStoredPrefetchEnabled(
          settings.find(s => s.key === 'prefetch_next_chapter_enabled')?.value === 'true',
        );

        for (const [key, value] of earlyEditsRef.current) {
          if (!settings.some((s) => s.key === key)) translationDraft.edit(key, value);
        }
        isLoadedRef.current = true;
        setIsLoaded(true);
      } catch (error) {
        console.error('Failed to load settings:', error);

      }
    };
    loadSettings();
    return () => {
      active = false;
    };
  }, []);

  useEffect(() => () => translationDraft.flush(), []);

  // A screen whose load failed shows defaults, which must not replace the stored values.
  const record = (key: string, value: string) => {
    if (isLoadedRef.current) translationDraft.edit(key, value);
    else earlyEditsRef.current.set(key, value);
  };
  const changeSystemPrompt = (value: string) => {
    setSystemPrompt(value);
    record('system_prompt', value);
  };

  const handleResetPrompt = async () => {
    const confirmed = await ask(translationMessages.confirmResetPrompt, {
      title: translationMessages.confirmResetPromptTitle,
      kind: 'warning',
    });
    if (confirmed) {
      changeSystemPrompt(translationMessages.defaultSystemPrompt);
    }
  };



  const textareaClass = `w-full rounded-lg px-3 py-2 text-sm focus:outline-none focus:border-blue-500 focus:ring-1 focus:ring-blue-500 transition-colors resize-y font-mono border ${isDark
      ? 'bg-slate-900 border-slate-700 text-white placeholder-slate-500'
      : 'bg-white border-slate-300 text-slate-900 placeholder-slate-400'
    }`;

  return (
    <div className="space-y-6">
      <div className={`border-b pb-4 ${isDark ? 'border-slate-700' : 'border-slate-200'}`}>
        <div className="flex flex-wrap items-center justify-between gap-3">
          <h2 className={`text-xl font-semibold ${isDark ? 'text-white' : 'text-slate-900'}`}>{translationMessages.title}</h2>
          <AutosaveStatus owner="translation" onRetry={() => translationDraft.save()} />
        </div>
        <p className={`text-sm mt-1 ${isDark ? 'text-slate-400' : 'text-slate-500'}`}>{translationMessages.description}</p>
      </div>

      <div className={`p-6 rounded-xl border space-y-4 ${isDark ? 'bg-slate-800 border-slate-700' : 'bg-white border-slate-200'}`}>
        <div>
          <label htmlFor={systemPromptId} className={`block text-sm font-medium mb-2 ${isDark ? 'text-slate-300' : 'text-slate-600'}`}>
            {translationMessages.systemPromptLabel}
          </label>
          <div className="space-y-3">
            <textarea
              id={systemPromptId}
              value={systemPrompt}
              onChange={(e) => changeSystemPrompt(e.target.value)}
              rows={10}
              className={textareaClass}
              placeholder={translationMessages.defaultSystemPrompt}
            />
            <div className="flex justify-between items-center">
              <p className={`text-xs ${isDark ? 'text-slate-500' : 'text-slate-400'}`}>
                <code className="text-blue-400">{`{{note}}`}</code> {translationMessages.systemPromptNoteHint},
                <code className="text-blue-400 ml-2">{`{{slot}}`}</code> {translationMessages.systemPromptSlotHint}
              </p>
              <Button variant="secondary" size="sm" onClick={handleResetPrompt}>
                {translationMessages.resetPrompt}
              </Button>
            </div>
          </div>
        </div>

        <div className={`border-t pt-4 ${isDark ? 'border-slate-700' : 'border-slate-200'}`}>
          <div className="space-y-2">
            <Toggle
              label={translationMessages.autoProperNounToggleLabel}
              checked={autoProperNounDictionaryEnabled}
              onChange={(enabled) => {
                setAutoProperNounDictionaryEnabled(enabled);
                record('auto_proper_noun_dictionary_enabled', enabled ? 'true' : 'false');
              }}
            />
            <p className={`text-xs ${isDark ? 'text-slate-500' : 'text-slate-400'}`}>
              {translationMessages.autoProperNounToggleDescription}
            </p>
          </div>
        </div>

        <div className={`border-t pt-4 ${isDark ? 'border-slate-700' : 'border-slate-200'}`}>
          <div className="space-y-2">
            <Toggle
              label={translationMessages.prefetchNextChapterToggleLabel}
              checked={prefetchChoice ?? storedPrefetchEnabled}
              // Saved at once, not with the debounced fields: a prefetch costs money.
              onChange={(enabled) => void choosePrefetch(enabled, resetRevision)}
              disabled={!isLoaded}
            />
            <p className={`text-xs ${isDark ? 'text-slate-500' : 'text-slate-400'}`}>
              {translationMessages.prefetchNextChapterToggleDescription}
            </p>
            {prefetchUnsaved && (
              <div role="alert" className="flex justify-between items-center gap-3">
                <p className={`text-xs ${isDark ? 'text-amber-400' : 'text-amber-600'}`}>
                  {translationMessages.prefetchNextChapterUnsaved}
                </p>
                <Button
                  variant="secondary"
                  size="sm"
                  onClick={() => choosePrefetch(prefetchChoice ?? storedPrefetchEnabled, resetRevision)}
                >
                  {translationMessages.prefetchNextChapterSaveAgain}
                </Button>
              </div>
            )}
          </div>
        </div>

        <div className={`border-t pt-4 ${isDark ? 'border-slate-700' : 'border-slate-200'}`}>
          <label htmlFor={translationNoteId} className={`block text-sm font-medium mb-2 ${isDark ? 'text-slate-300' : 'text-slate-600'}`}>{translationMessages.translationNoteLabel}</label>
          <textarea
            id={translationNoteId}
            value={translationNote}
            onChange={(e) => {
              setTranslationNote(e.target.value);
              record('translation_note', e.target.value);
            }}
            rows={4}
            className={textareaClass}
            placeholder={translationMessages.translationNotePlaceholder}
          />
          <p className={`mt-1 text-xs ${isDark ? 'text-slate-500' : 'text-slate-400'}`}>
            {translationMessages.translationNoteDescription}
          </p>
        </div>

        <div className={`border-t pt-4 ${isDark ? 'border-slate-700' : 'border-slate-200'}`}>
          <label htmlFor={substitutionsId} className={`block text-sm font-medium mb-2 ${isDark ? 'text-slate-300' : 'text-slate-600'}`}>{translationMessages.substitutionsLabel}</label>
          <textarea
            id={substitutionsId}
            value={substitutions}
            onChange={(e) => {
              setSubstitutions(e.target.value);
              record('substitutions', e.target.value);
            }}
            rows={6}
            className={textareaClass}
            placeholder={translationMessages.substitutionsPlaceholder}
          />
          <p className={`mt-1 text-xs ${isDark ? 'text-slate-500' : 'text-slate-400'}`}>
            {translationMessages.substitutionsDescription}{' '}
            <code className="text-blue-400">{translationMessages.substitutionsFormat}</code>
          </p>
        </div>
      </div>
    </div>
  );
};
