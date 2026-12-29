import { getMessages } from '../../i18n';
import { invoke } from '../../platform/client';
import { useAutosaveStore, type AutosaveOwner, type AutosaveStatus } from '../../stores/autosaveStore';
import { useUIStore } from '../../stores/uiStore';
import { getResetRevision, runSettingsSave } from '../../utils/resetAllGate';

export type SettingEntry = { key: string; value: string };

/**
 * The edits of one settings screen that are not stored yet, by setting key.
 *
 * It lives outside the component, so an edit whose save failed is still there when the screen opens
 * again. An edit leaves the draft only after `set_setting` stored that value.
 */
export class SettingsDraft {
  private readonly owner: Extract<AutosaveOwner, 'translation' | 'view'>;
  private readonly delayMs: number;
  private readonly onStored: () => void;
  private readonly edits = new Map<string, string>();
  /** The revision of the settings that the edits were made on. */
  private revision: string | undefined;
  private timer: ReturnType<typeof setTimeout> | undefined;
  private saving = false;
  private saveAgain = false;
  /** Changes with each discard, so a save that still runs then does not touch later edits. */
  private generation = 0;
  private lastLoad = 0;

  constructor(owner: Extract<AutosaveOwner, 'translation' | 'view'>, delayMs: number, onStored = () => {}) {
    this.owner = owner;
    this.delayMs = delayMs;
    this.onStored = onStored;
  }

  /**
   * Reads the stored settings with the unsaved edits on top. Drops edits made before a Reset All.
   *
   * `early` holds the edits that the screen collects while the read runs. An early edit of a setting
   * without a value is saved, also when the screen closed before the read ended.
   */
  async load(early: ReadonlyMap<string, string>): Promise<SettingEntry[]> {
    // A save can end while the read runs, after the read took the older value.
    const editsBefore = new Map(this.edits);
    const load = ++this.lastLoad;
    let settings: SettingEntry[];
    try {
      settings = await invoke<SettingEntry[]>('get_settings');
    } catch (error) {
      // The screen now shows defaults. They belong to no known revision.
      if (load === this.lastLoad && this.edits.size === 0) this.revision = undefined;
      throw error;
    }
    // A load of a closed screen can end after the load of the reopened one.
    if (load !== this.lastLoad) return settings;
    const loaded = this.merge(settings, editsBefore);
    for (const [key, value] of early) {
      if (!loaded.some((setting) => setting.key === key)) this.edit(key, value);
    }
    return loaded;
  }

  private merge(settings: SettingEntry[], editsBefore: Map<string, string>): SettingEntry[] {
    const revision = getResetRevision(settings);
    if (revision !== this.revision) {
      this.discard();
      this.revision = revision;
      return settings;
    }
    if (this.edits.size === 0 && !this.saving) this.setStatus('idle');
    const unsaved = new Map([...editsBefore, ...this.edits]);
    return [
      ...settings.filter(({ key }) => !unsaved.has(key)),
      ...[...unsaved].map(([key, value]) => ({ key, value })),
    ];
  }

  /** The unsaved value of a setting, for a screen whose load failed. */
  unsaved(key: string): string | undefined {
    return this.edits.get(key);
  }

  /** Records an edit and saves it when no other edit follows within the delay. */
  edit(key: string, value: string): void {
    this.edits.set(key, value);
    if (!this.saving) this.setStatus('dirty');
    clearTimeout(this.timer);
    this.timer = setTimeout(() => this.save(), this.delayMs);
  }

  /** Saves now, also the edits of a failed save. */
  save(): void {
    clearTimeout(this.timer);
    this.timer = undefined;
    if (this.edits.size === 0) return;
    if (this.saving) {
      this.saveAgain = true;
      return;
    }
    void runSettingsSave(this.owner, () => this.store());
  }

  /** Saves an edit that still waits for its delay, when the screen closes. */
  flush(): void {
    if (this.timer !== undefined) this.save();
  }

  discard(): void {
    clearTimeout(this.timer);
    this.timer = undefined;
    this.saveAgain = false;
    this.generation += 1;
    this.edits.clear();
    this.setStatus('idle');
  }

  private async store(): Promise<void> {
    // A save that Reset All held can start after a newer one.
    if (this.saving || this.edits.size === 0) return;
    this.saving = true;
    this.setStatus('saving');
    const sent = [...this.edits];
    const { generation, revision: resetRevision } = this;
    // allSettled: the save ends only after every IPC settled, so Reset All waits for all of them.
    const results = await Promise.allSettled(
      sent.map(([key, value]) => invoke('set_setting', { resetRevision, key, value })),
    );
    this.saving = false;
    if (generation === this.generation) this.settle(sent, results);
    else this.setStatus(this.edits.size === 0 ? 'idle' : 'dirty');

    if (this.saveAgain) {
      this.saveAgain = false;
      this.save();
    }
  }

  private settle(sent: [string, string][], results: PromiseSettledResult<unknown>[]): void {
    results.forEach((result, index) => {
      const [key, value] = sent[index];
      if (result.status === 'fulfilled' && this.edits.get(key) === value) this.edits.delete(key);
    });
    if (results.some(({ status }) => status === 'fulfilled')) this.onStored();

    const failure = results.find((result) => result.status === 'rejected');
    if (failure) {
      console.error('Failed to save settings:', failure.reason);
      const { language, showError } = useUIStore.getState();
      const { reason } = failure;
      showError(
        getMessages(language).settings.autosave.failedToast,
        reason instanceof Error ? reason.message : String(reason),
      );
    }
    if (this.edits.size === 0) this.setStatus(failure ? 'idle' : 'saved');
    else this.setStatus(failure ? 'failed' : 'dirty');
  }

  private setStatus(status: AutosaveStatus): void {
    useAutosaveStore.getState().setStatus(this.owner, status);
  }
}

export const translationDraft = new SettingsDraft('translation', 500);
export const viewDraft = new SettingsDraft('view', 300, () => useUIStore.getState().bumpViewConfigVersion());
