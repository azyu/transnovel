import { create } from 'zustand';
import { isUILanguage, type UILanguage } from '../i18n';
import type { SettingsTab, TabType } from '../types';
import { isWeb } from '../platform/runtime';
import { readLocal } from '../utils/storage';

interface ToastData {
  message: string;
  type: 'success' | 'error';
  detail?: string;
}

interface UIState {
  currentTab: TabType;
  setTab: (tab: TabType) => void;

  settingsTab: SettingsTab;
  setSettingsTab: (tab: SettingsTab) => void;

  theme: 'dark' | 'light';
  setTheme: (theme: 'dark' | 'light') => void;
  toggleTheme: () => void;

  language: UILanguage;
  setLanguage: (language: UILanguage) => void;

  toast: ToastData | null;
  showToast: (message: string) => void;
  showError: (message: string, detail?: string) => void;
  hideToast: () => void;

  viewConfigVersion: number;
  bumpViewConfigVersion: () => void;
}

function initialLanguage(): UILanguage {
  if (!isWeb) return 'ko';
  const saved = readLocal('transnovel.ui_language');
  if (saved && isUILanguage(saved)) return saved;
  return navigator.language.startsWith('ko') ? 'ko' : 'en';
}

export const useUIStore = create<UIState>((set) => ({
  currentTab: 'translation',
  setTab: (tab) => set({ currentTab: tab }),

  settingsTab: 'llm',
  setSettingsTab: (tab) => set({ settingsTab: tab }),

  theme: isWeb && readLocal('transnovel.theme') === 'light' ? 'light' : 'dark',
  setTheme: (theme) => set({ theme }),
  toggleTheme: () => set((s) => ({ theme: s.theme === 'dark' ? 'light' : 'dark' })),

  language: initialLanguage(),
  setLanguage: (language) => set({ language }),

  toast: null,
  showToast: (message) => set({ toast: { message, type: 'success' } }),
  showError: (message, detail) => set({ toast: { message, type: 'error', detail } }),
  hideToast: () => set({ toast: null }),

  viewConfigVersion: 0,
  bumpViewConfigVersion: () => set((s) => ({ viewConfigVersion: s.viewConfigVersion + 1 })),
}));
