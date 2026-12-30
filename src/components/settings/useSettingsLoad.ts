import { useCallback, useEffect, useState } from 'react';
import type { SettingEntry, SettingsDraft } from './settingsDraft';

/**
 * Loads the settings of a screen and passes them to `show`, which must be stable.
 *
 * The screen must stay locked until `isLoaded`. Until then it shows defaults, and an edit would
 * replace the stored values with them.
 */
export function useSettingsLoad(draft: SettingsDraft, show: (settings: SettingEntry[]) => void) {
  const [isLoaded, setIsLoaded] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [attempt, setAttempt] = useState(0);
  const [failedAttempt, setFailedAttempt] = useState(-1);

  useEffect(() => {
    let active = true;
    const load = async () => {
      try {
        const settings = await draft.load();
        if (!active) return;
        show(settings);
        setError(null);
        setIsLoaded(true);
      } catch (reason) {
        if (!active) return;
        console.error('Failed to load settings:', reason);
        setError(reason instanceof Error ? reason.message : String(reason));
        setFailedAttempt(attempt);
      }
    };
    void load();
    return () => {
      active = false;
    };
  }, [draft, show, attempt]);

  useEffect(() => () => draft.flush(), [draft]);

  const retry = useCallback(() => setAttempt((current) => current + 1), []);
  /** Records an edit. Refuses it before the load, because React can still run a handler of a locked control. */
  const edit = (key: string, value: string): boolean => {
    if (isLoaded) draft.edit(key, value);
    return isLoaded;
  };
  return { isLoaded, edit, error, isRetrying: error !== null && failedAttempt !== attempt, retry };
}
