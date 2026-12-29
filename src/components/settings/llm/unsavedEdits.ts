import { PendingEdits } from './pendingEdits';
import { PendingKeys } from './pendingKeys';

/**
 * The unsaved work of the LLM settings screen. It lives outside the component, so edits and typed
 * keys whose save failed are still there when the screen opens again.
 */
export const unsavedLlm = {
  edits: new PendingEdits(),
  keys: new PendingKeys(),
  /** The revision of the settings that the edits were made on. */
  resetRevision: undefined as string | undefined,

  discard(): void {
    this.edits = new PendingEdits();
    this.keys = new PendingKeys();
  },
};
