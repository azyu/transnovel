import { runSettingsSave } from '../../../utils/resetAllGate';

type Save = () => Promise<void>;

// One queue for every mount of the LLM settings screen: a save of a closed screen can still run.
let waiting: Save | null = null;
let draining: Promise<void> | null = null;

/** Settles when the next waiting save has run, also when Reset All holds it first. */
const runNext = () =>
  new Promise<void>((resolve) => {
    void runSettingsSave('llm', async () => {
      const save = waiting;
      waiting = null;
      try {
        await save?.();
      } catch (error) {
        console.error('Failed to save settings:', error);
      } finally {
        resolve();
      }
    });
  });

const drain = async () => {
  while (waiting) await runNext();
  draining = null;
};

/**
 * Runs the saves one at a time. A save requested while one runs waits and replaces any save
 * already waiting, so an older provider list never lands after a newer one. Each save goes through
 * `runSettingsSave` when it starts, so Reset All waits for the running one and holds the next.
 */
export const queueLlmSave = (save: Save): void => {
  waiting = save;
  draining ??= drain();
};

/**
 * Settles when no save runs or waits. A save that Reset All holds counts as waiting: it settles
 * after a busy or failed reset, and a committed reset reloads the window instead.
 */
export const llmSavesSettled = (): Promise<void> => draining ?? Promise.resolve();
