import { isResetAllRunning } from './resetAllGate';
import { readLocal, writeLocal } from './storage';

const MAX_HISTORY = 5;

export interface UrlHistoryItem {
  url: string;
  novelTitle?: string;
  chapterNumber?: number;
  title?: string;
}

export const getUrlHistory = (key: string): UrlHistoryItem[] => {
  try {
    const stored = readLocal(key);
    if (!stored) return [];
    const parsed: unknown = JSON.parse(stored);
    if (!Array.isArray(parsed)) return [];
    return parsed.map(item => typeof item === 'string' ? { url: item } : item)
      .filter(item => typeof item?.url === 'string'
        && (item.novelTitle === undefined || typeof item.novelTitle === 'string')
        && (item.title === undefined || typeof item.title === 'string')
        && (item.chapterNumber === undefined || Number.isInteger(item.chapterNumber)))
      .slice(0, MAX_HISTORY);
  } catch {
    return [];
  }
};

export const saveUrlHistory = (key: string, url: string, meta?: { novelTitle?: string; chapterNumber?: number; title?: string }) => {
  // Reset All clears the history; a screen that re-renders before the reload must not add it back.
  if (isResetAllRunning()) return;
  const history = getUrlHistory(key).filter(item => item.url !== url);
  history.unshift({ url, ...meta });
  writeLocal(key, JSON.stringify(history.slice(0, MAX_HISTORY)));
};
