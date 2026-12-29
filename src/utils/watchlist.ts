import type { WatchlistItem } from '../types';

export const isWatchlistSupportedSite = (site: string): boolean =>
  site === 'syosetu' || site === 'nocturne' || site === 'kakuyomu';

export const buildWatchlistWorkUrl = (site: string, novelId: string): string | null => {
  if (site === 'syosetu') {
    return `https://ncode.syosetu.com/${novelId}/`;
  }

  if (site === 'nocturne') {
    return `https://novel18.syosetu.com/${novelId}/`;
  }

  if (site === 'kakuyomu') {
    return `https://kakuyomu.jp/works/${novelId}`;
  }
  return null;
};

export const getKakuyomuWorkId = (url: string): string | null => {
  try {
    // Same URL forms as `WORK_URL` in the Rust Kakuyomu parser. The browser server also normalizes the URL first.
    return /^https?:\/\/kakuyomu\.jp\/works\/([0-9]+)(?:\/episodes\/[0-9]+)?\/?(?:[?#].*)?$/.exec(new URL(url).href)?.[1] ?? null;
  } catch {
    return null;
  }
};

export const formatWatchlistSiteLabel = (site: string): string => {
  if (site === 'syosetu') {
    return 'Syosetu';
  }

  if (site === 'nocturne') {
    return 'Novel18';
  }

  if (site === 'kakuyomu') {
    return 'Kakuyomu';
  }
  return site;
};

export const getWatchlistItemKey = (
  itemOrSite: Pick<WatchlistItem, 'site' | 'novelId'> | string,
  novelId?: string,
): string => {
  if (typeof itemOrSite === 'string') {
    return `${itemOrSite}:${novelId ?? ''}`;
  }

  return `${itemOrSite.site}:${itemOrSite.novelId}`;
};
