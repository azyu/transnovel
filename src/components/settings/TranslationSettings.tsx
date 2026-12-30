import { useCallback, useId, useState } from 'react';
import { ask } from '@tauri-apps/plugin-dialog';
import { Button } from '../common/Button';
import { Toggle } from '../common/Toggle';
import { useUIStore } from '../../stores/uiStore';
import { useTranslationStore } from '../../stores/translationStore';
import { getResetRevision } from '../../utils/resetAllGate';
import { AutosaveStatus } from './AutosaveStatus';
import { LoadFailure } from './LoadFailure';
import { translationDraft, type SettingEntry } from './settingsDraft';
import { useSettingsLoad } from './useSettingsLoad';
import { useSettingsMessages } from './useSettingsMessages';

export const TranslationSettings: React.FC = () => {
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

  const showSettings = useCallback((settings: SettingEntry[]) => {
    const stored = (key: string) => settings.find((s) => s.key === key)?.value;
    setResetRevision(getResetRevision(settings));
    setSystemPrompt(stored('system_prompt') ?? '');
    setTranslationNote(stored('translation_note') ?? '');
    setSubstitutions(stored('substitutions') ?? '');
    setAutoProperNounDictionaryEnabled(stored('auto_proper_noun_dictionary_enabled') !== 'false');
    setStoredPrefetchEnabled(stored('prefetch_next_chapter_enabled') === 'true');
  }, []);
  const { isLoaded, error, isRetrying, retry, edit } = useSettingsLoad(translationDraft, showSettings);

  const changeSystemPrompt = (value: string) => {
    if (edit('system_prompt', value)) setSystemPrompt(value);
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

      {error !== null && (
        <LoadFailure
          title={settingsMessages.load.translationFailed}
          detail={error}
          isRetrying={isRetrying}
          onRetry={retry}
        />
      )}

      <fieldset
        disabled={!isLoaded}
        className={`min-w-0 p-6 rounded-xl border space-y-4 disabled:opacity-50 disabled:pointer-events-none ${isDark ? 'bg-slate-800 border-slate-700' : 'bg-white border-slate-200'}`}
      >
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
                if (edit('auto_proper_noun_dictionary_enabled', enabled ? 'true' : 'false')) {
                  setAutoProperNounDictionaryEnabled(enabled);
                }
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
              onChange={(enabled) => {
                if (isLoaded) void choosePrefetch(enabled, resetRevision);
              }}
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
              if (edit('translation_note', e.target.value)) setTranslationNote(e.target.value);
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
              if (edit('substitutions', e.target.value)) setSubstitutions(e.target.value);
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
      </fieldset>
    </div>
  );
};
