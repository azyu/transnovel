import { create } from 'zustand';

// Destructive actions stay locked across settings screen remounts.
interface CacheDeletionState {
  isClearingAll: boolean;
  // `${site}:${novel_id}` of the per-novel deletion in progress.
  clearingNovelKey: string | null;
  isResetting: boolean;
  setClearingAll: (isClearingAll: boolean) => void;
  setClearingNovelKey: (key: string | null) => void;
  setResetting: (isResetting: boolean) => void;
}

export const useCacheDeletionStore = create<CacheDeletionState>((set) => ({
  isClearingAll: false,
  clearingNovelKey: null,
  isResetting: false,
  setClearingAll: (isClearingAll) => set({ isClearingAll }),
  setClearingNovelKey: (clearingNovelKey) => set({ clearingNovelKey }),
  setResetting: (isResetting) => set({ isResetting }),
}));
