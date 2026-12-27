import { invoke, type InvokeArgs, type InvokeOptions } from '@tauri-apps/api/core';
import { getMessages } from '../i18n';
import { useUIStore } from '../stores/uiStore';
import { useCacheDeletionStore } from '../stores/cacheDeletionStore';

type SettingsSave = () => Promise<void>;

/** Each pending save carries the revision of the snapshot that supplied its values. */
export const getResetRevision = (settings: { key: string; value: string }[]) =>
  settings.find(({ key }) => key === 'reset_revision')?.value;

let running = false;
const inFlight = new Set<Promise<void>>();
const held = new Map<string, SettingsSave>();

/** Records work until it settles, whether it succeeds or fails, so the reset waits for all of it. */
const track = <T,>(work: Promise<T>): Promise<T> => {
  const settled = work.then(
    () => undefined,
    () => undefined,
  );
  inFlight.add(settled);
  void settled.then(() => inFlight.delete(settled));
  return work;
};

const start = <T,>(operation: () => Promise<T>): Promise<T> => {
  try {
    return track(operation());
  } catch (error) {
    return Promise.reject(error);
  }
};

/**
 * Takes the Reset All lock synchronously, so a double click or a remounted screen cannot open a
 * second confirmation.
 */
export const tryBeginResetAll = (): boolean => {
  const { isClearingAll, clearingNovelKey, isResetting, setResetting } = useCacheDeletionStore.getState();
  if (isClearingAll || clearingNovelKey !== null || isResetting) return false;
  setResetting(true);
  return true;
};

/** Releases the lock after a cancelled, busy or failed reset. A committed reset keeps it until the reload. */
export const endResetAll = (): void => {
  useCacheDeletionStore.getState().setResetting(false);
};

/** True from the confirmed reset until a busy result, a failure or the reload after it. */
export const isResetAllRunning = (): boolean => running;

/**
 * Runs a settings save, or holds it while Reset All runs. The settings tabs stay mounted while
 * hidden, so their debounced saves can fire during a reset. Only the latest save of an owner is held.
 */
export const runSettingsSave = (owner: string, save: SettingsSave): Promise<void> => {
  if (running) {
    held.set(owner, save);
    return Promise.resolve();
  }
  return start(save);
};

/**
 * Runs work that writes app data, such as a chapter fetch or a watchlist add. While Reset All runs
 * the work is refused, because data it writes after the deletion would outlive the reset.
 */
export const runResetSensitive = <T,>(operation: () => Promise<T>): Promise<T> => {
  if (running) {
    const language = useUIStore.getState().language;
    return Promise.reject(new Error(getMessages(language).settings.advanced.resetAllRunning));
  }
  return start(operation);
};

/** `invoke` for commands that write app data; see {@link runResetSensitive}. */
export const resetSensitiveInvoke = <T,>(
  cmd: string,
  args?: InvokeArgs,
  options?: InvokeOptions,
): Promise<T> => runResetSensitive(() => invoke<T>(cmd, args, options));

/** Holds new saves, refuses new work and waits until every started save and work settled. */
export const suspendForResetAll = async (): Promise<void> => {
  running = true;
  while (inFlight.size > 0) {
    await Promise.all([...inFlight]);
  }
};

/** Runs the held saves after a busy or failed reset. After a committed reset the reload drops them. */
export const resumeAfterResetAll = (): void => {
  running = false;
  const saves = [...held];
  held.clear();
  for (const [owner, save] of saves) {
    void runSettingsSave(owner, save);
  }
};
