import { create } from 'zustand';

export type AutosaveStatus = 'idle' | 'dirty' | 'saving' | 'saved' | 'failed';
export type AutosaveOwner = 'llm' | 'translation' | 'view';

interface AutosaveState {
  status: Record<AutosaveOwner, AutosaveStatus>;
  setStatus: (owner: AutosaveOwner, status: AutosaveStatus) => void;
}

/** The save state of each settings screen. It outlives the screen, because an unsaved edit does too. */
export const useAutosaveStore = create<AutosaveState>((set) => ({
  status: { llm: 'idle', translation: 'idle', view: 'idle' },
  setStatus: (owner, status) => set((state) => ({ status: { ...state.status, [owner]: status } })),
}));
