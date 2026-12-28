import { useCallback, useEffect, useRef } from 'react';
import { invoke } from '../platform/client';
import { getMessages, isUILanguage, type UILanguage } from '../i18n';
import { useUIStore } from '../stores/uiStore';
import { getResetRevision, runSettingsSave } from '../utils/resetAllGate';

type SettingEntry = { key: string; value: string };

// One queue for every user of the hook, so that writes keep the order of the choices.
let languageSave: Promise<void> = Promise.resolve();

export const loadUILanguageFlow = async (
  invokeFn: typeof invoke,
  setLanguage: (language: UILanguage) => void,
  shouldApply: () => boolean = () => true,
) => {
  const settings = await invokeFn<SettingEntry[]>('get_settings');
  if (!Array.isArray(settings)) {
    return;
  }
  const savedLanguage = settings.find((entry) => entry.key === 'ui_language')?.value;

  if (savedLanguage && isUILanguage(savedLanguage) && shouldApply()) {
    setLanguage(savedLanguage);
  }
};

export const saveUILanguageFlow = async (
  invokeFn: typeof invoke,
  language: UILanguage,
) =>
  // The queue is inside the gate, so a save that Reset All held and then resumed is ordered too.
  runSettingsSave('ui-language', () => {
    const save = languageSave.then(async () => {
      // The header can outlive a reset in another instance. The choice belongs to this click.
      const settings = await invokeFn<SettingEntry[]>('get_settings');
      await invokeFn('set_setting', {
        resetRevision: getResetRevision(settings),
        key: 'ui_language',
        value: language,
      });
    });
    languageSave = save.catch(() => undefined);
    return save;
  });

export const useUILanguage = () => {
  const language = useUIStore((state) => state.language);
  const setLanguage = useUIStore((state) => state.setLanguage);
  const userChangedLanguageRef = useRef(false);

  useEffect(() => {
    void loadUILanguageFlow(invoke, setLanguage, () => !userChangedLanguageRef.current).catch(
      console.error,
    );
  }, [setLanguage]);

  const updateLanguage = useCallback(async (nextLanguage: UILanguage) => {
    userChangedLanguageRef.current = true;
    setLanguage(nextLanguage);
    try {
      await saveUILanguageFlow(invoke, nextLanguage);
    } catch (error) {
      console.error('Failed to persist UI language:', error);
    }
  }, [setLanguage]);

  return {
    language,
    messages: getMessages(language),
    setLanguage: updateLanguage,
  };
};
