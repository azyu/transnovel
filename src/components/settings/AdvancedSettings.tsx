import { useEffect, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { ask, message } from '@tauri-apps/plugin-dialog';
import { Button } from '../common/Button';
import { useUIStore } from '../../stores/uiStore';
import { useDebugStore } from '../../stores/debugStore';
import { useCacheDeletionStore } from '../../stores/cacheDeletionStore';
import { reloadApp } from '../../utils/reloadApp';
import {
  endResetAll,
  resumeAfterResetAll,
  suspendForResetAll,
  tryBeginResetAll,
} from '../../utils/resetAllGate';
import { useSettingsMessages } from './useSettingsMessages';
import { WebServerSettings } from './WebServerSettings';

interface NovelCacheStats {
  novel_id: string;
  title: string | null;
  site: string | null;
  count: number;
  total_hits: number;
}

interface CacheStatsDetailed {
  total_count: number;
  total_hits: number;
  by_novel: NovelCacheStats[];
}

const SITE_DOMAIN_LABELS: Record<string, string> = {
  syosetu: 'ncode.syosetu.com',
  nocturne: 'novel18.syosetu.com',
  hameln: 'syosetu.org',
  kakuyomu: 'kakuyomu.jp',
};

const formatNovelCacheLabel = (
  novel: NovelCacheStats,
  settingsMessages: ReturnType<typeof useSettingsMessages>,
): string => {
  const title = novel.title?.trim() || settingsMessages.advanced.unknownNovelTitle;
  const domain = novel.site
    ? (SITE_DOMAIN_LABELS[novel.site] ?? novel.site)
    : settingsMessages.advanced.unknownSite;
  return `${title} | ${domain} | ${novel.novel_id}`;
};

const getNovelCacheKey = (novel: NovelCacheStats): string =>
  `${novel.site ?? ''}:${novel.novel_id}`;

export const AdvancedSettings: React.FC = () => {
  const [cacheStats, setCacheStats] = useState<CacheStatsDetailed | null>(null);
  const isClearing = useCacheDeletionStore((s) => s.isClearingAll);
  const clearingNovelId = useCacheDeletionStore((s) => s.clearingNovelKey);
  // One cache deletion request at a time: a full clear and a per-novel
  // deletion lock each other out, from the confirmation onward.
  const isCacheDeletionBusy = isClearing || clearingNovelId !== null;
  const isResetting = useCacheDeletionStore((s) => s.isResetting);
  const theme = useUIStore((s) => s.theme);
  const { debugMode, setDebugMode } = useDebugStore();
  const settingsMessages = useSettingsMessages();
  const isDark = theme === 'dark';

  const loadCacheStats = async () => {
    try {
      const stats = await invoke<CacheStatsDetailed>('get_cache_stats_detailed');
      setCacheStats(stats);
    } catch (error) {
      console.error('Failed to load cache stats:', error);
    }
  };

  useEffect(() => {
    queueMicrotask(() => {
      void loadCacheStats();
    });
  }, []);

  const handleClearCache = async (e: React.MouseEvent) => {
    e.preventDefault();
    e.stopPropagation();
    
    const { isClearingAll, clearingNovelKey, isResetting, setClearingAll } = useCacheDeletionStore.getState();
    if (isClearingAll || clearingNovelKey !== null || isResetting) return;

    // Lock from the confirmation onward, so a remounted screen cannot open
    // a second dialog and start another clear.
    setClearingAll(true);
    try {
      const confirmed = await ask(settingsMessages.advanced.confirmClearCache, {
        title: settingsMessages.advanced.confirmClearCacheTitle,
        kind: 'warning',
      });
      if (!confirmed) return;

      const deleted = await invoke<number>('clear_cache');
      await message(settingsMessages.advanced.clearCacheSuccess(deleted), {
        title: settingsMessages.advanced.clearCacheSuccessTitle,
      });
      await loadCacheStats();
    } catch (error) {
      await message(settingsMessages.advanced.clearCacheFailed(String(error)), {
        title: settingsMessages.advanced.clearCacheFailedTitle,
        kind: 'error',
      });
    } finally {
      setClearingAll(false);
    }
  };

  const handleClearNovelCache = async (e: React.MouseEvent, novel: NovelCacheStats) => {
    e.preventDefault();
    e.stopPropagation();

    const { isClearingAll, clearingNovelKey, isResetting, setClearingNovelKey } = useCacheDeletionStore.getState();
    if (isClearingAll || clearingNovelKey !== null || isResetting) return;

    const target = formatNovelCacheLabel(novel, settingsMessages);
    // Lock every per-novel delete button from the confirmation onward,
    // so a second dialog or request cannot start for another row.
    setClearingNovelKey(getNovelCacheKey(novel));
    try {
      const confirmed = await ask(
        settingsMessages.advanced.confirmClearNovelCache(target, novel.count),
        {
          title: settingsMessages.advanced.confirmClearNovelCacheTitle,
          kind: 'warning',
        },
      );
      if (!confirmed) return;

      let deleted: number | null = null;
      let failure: unknown = null;
      try {
        deleted = await invoke<number>('clear_cache_by_novel', {
          site: novel.site,
          novelId: novel.novel_id,
        });
      } catch (error) {
        failure = error;
      }

      // Reload after either outcome: the command can fail after deleting some rows.
      await loadCacheStats();

      if (deleted !== null) {
        await message(settingsMessages.advanced.clearNovelCacheSuccess(target, deleted), {
          title: settingsMessages.advanced.clearCacheSuccessTitle,
        });
      } else {
        await message(
          settingsMessages.advanced.clearNovelCacheFailed(target, novel.count, String(failure)),
          {
            title: settingsMessages.advanced.clearCacheFailedTitle,
            kind: 'error',
          },
        );
      }
    } finally {
      setClearingNovelKey(null);
    }
  };

  const handleResetAll = async (e: React.MouseEvent) => {
    e.preventDefault();
    e.stopPropagation();

    // Taken synchronously, so a double click or a remounted screen cannot open a second dialog.
    if (!tryBeginResetAll()) return;
    try {
      const confirmed =
        (await ask(settingsMessages.advanced.confirmResetAll, {
          title: settingsMessages.advanced.confirmResetAllTitle,
          kind: 'warning',
        })) &&
        (await ask(settingsMessages.advanced.confirmResetAllFinal, {
          title: settingsMessages.advanced.confirmResetAllFinalTitle,
          kind: 'warning',
        }));
      if (!confirmed) {
        endResetAll();
        return;
      }
      await suspendForResetAll();
      const outcome = await invoke<'completed' | 'busy'>('reset_all');
      if (outcome === 'busy') {
        resumeAfterResetAll();
        endResetAll();
        try {
          await message(settingsMessages.advanced.resetAllBusy, {
            title: settingsMessages.advanced.resetAllFailedTitle,
            kind: 'warning',
          });
        } catch (dialogError) {
          console.error('Failed to show the reset result:', dialogError);
        }
        return;
      }
    } catch (error) {
      resumeAfterResetAll();
      endResetAll();
      try {
        await message(settingsMessages.advanced.resetAllFailed(String(error)), {
          title: settingsMessages.advanced.resetAllFailedTitle,
          kind: 'error',
        });
      } catch (dialogError) {
        console.error('Failed to show the reset error:', dialogError);
      }
      return;
    }

    // The data is deleted from here on: later errors must not report it as kept, and settings
    // saves stay held until the reload.
    let historyCleared = true;
    for (const key of ['url_history_chapter', 'url_history']) {
      try {
        localStorage.removeItem(key);
      } catch {
        historyCleared = false;
      }
    }
    try {
      await message(
        historyCleared
          ? settingsMessages.advanced.resetAllSuccess
          : settingsMessages.advanced.resetAllSuccessHistoryKept,
        { title: settingsMessages.advanced.resetAllSuccessTitle },
      );
    } catch (dialogError) {
      console.error('Failed to show the reset result:', dialogError);
    }
    reloadApp();
  };

  return (
    <div className="space-y-6">
      <div className={`border-b pb-4 ${isDark ? 'border-slate-700' : 'border-slate-200'}`}>
        <h2 className={`text-xl font-semibold ${isDark ? 'text-white' : 'text-slate-900'}`}>{settingsMessages.advanced.title}</h2>
        <p className={`text-sm mt-1 ${isDark ? 'text-slate-400' : 'text-slate-500'}`}>{settingsMessages.advanced.description}</p>
      </div>

      <WebServerSettings />
      <div className={`p-6 rounded-xl border space-y-6 ${isDark ? 'bg-slate-800 border-slate-700' : 'bg-white border-slate-200'}`}>
        <div>
          <h3 className={`text-lg font-medium mb-2 ${isDark ? 'text-white' : 'text-slate-900'}`}>{settingsMessages.advanced.cache.title}</h3>
          <p className={`text-sm mb-4 ${isDark ? 'text-slate-400' : 'text-slate-500'}`}>
            {settingsMessages.advanced.cache.description}
          </p>
          <div className="space-y-3">
            <div className={`flex items-center justify-between p-4 rounded-lg border ${isDark ? 'bg-slate-900/50 border-slate-700/50' : 'bg-slate-50 border-slate-200'}`}>
              <div>
                <p className={`text-sm ${isDark ? 'text-slate-300' : 'text-slate-600'}`}>
                  {settingsMessages.advanced.cache.totalCacheLabel}{' '}
                  <span className={`font-mono ${isDark ? 'text-white' : 'text-slate-900'}`}>{cacheStats?.total_count ?? '-'}</span>{settingsMessages.advanced.cache.countUnit}
                  <span className={`ml-4 ${isDark ? 'text-slate-400' : 'text-slate-500'}`}>
                    {settingsMessages.advanced.cache.totalHitsLabel}{' '}
                    <span className={`font-mono ${isDark ? 'text-white' : 'text-slate-900'}`}>{cacheStats?.total_hits ?? '-'}</span>{settingsMessages.advanced.cache.hitsUnit}
                  </span>
                </p>
              </div>
              <Button
                variant="danger"
                size="sm"
                onClick={handleClearCache}
                isLoading={isClearing}
                disabled={isResetting || isCacheDeletionBusy || !cacheStats || cacheStats.total_count === 0}
              >
                {settingsMessages.advanced.cache.clearAction}
              </Button>
            </div>

            {cacheStats && cacheStats.by_novel.length > 0 && (
              <div className={`rounded-lg border ${isDark ? 'border-slate-700/50' : 'border-slate-200'}`}>
                <div className={`px-4 py-2 border-b ${isDark ? 'border-slate-700/50 bg-slate-900/30' : 'border-slate-200 bg-slate-50'}`}>
                  <p className={`text-xs font-medium ${isDark ? 'text-slate-400' : 'text-slate-500'}`}>{settingsMessages.advanced.cache.byNovelTitle}</p>
                </div>
                <div className="max-h-48 overflow-y-auto">
                  {cacheStats.by_novel.map((novel) => (
                    <div
                      key={`${novel.site ?? 'unknown'}:${novel.novel_id}`}
                      className={`flex items-center justify-between px-4 py-2 border-b last:border-b-0 ${isDark ? 'border-slate-700/30' : 'border-slate-100'}`}
                    >
                      <div className="flex-1 min-w-0 mr-4">
                        <p
                          className={`text-sm truncate ${isDark ? 'text-slate-300' : 'text-slate-700'}`}
                          title={formatNovelCacheLabel(novel, settingsMessages)}
                        >
                          {formatNovelCacheLabel(novel, settingsMessages)}
                        </p>
                        <p className={`text-xs ${isDark ? 'text-slate-500' : 'text-slate-400'}`}>
                          {settingsMessages.advanced.cache.novelUsage(novel.count, novel.total_hits)}
                        </p>
                      </div>
                      <Button
                        variant="secondary"
                        size="sm"
                        onClick={(e) => handleClearNovelCache(e, novel)}
                        isLoading={clearingNovelId === getNovelCacheKey(novel)}
                        disabled={isResetting || isCacheDeletionBusy}
                      >
                        {settingsMessages.advanced.cache.deleteAction}
                      </Button>
                    </div>
                  ))}
                </div>
              </div>
            )}
          </div>
        </div>

        <div className={`border-t pt-6 ${isDark ? 'border-slate-700' : 'border-slate-200'}`}>
          <div className="flex items-center justify-between mb-2">
            <h3 className={`text-lg font-medium ${isDark ? 'text-white' : 'text-slate-900'}`}>{settingsMessages.advanced.debugMode.title}</h3>
            <button
              type="button"
              onClick={() => setDebugMode(!debugMode)}
              role="switch"
              aria-checked={debugMode}
              aria-label={settingsMessages.advanced.debugMode.ariaLabel}
              className={`relative inline-flex h-6 w-11 items-center rounded-full transition-colors ${
                debugMode 
                  ? 'bg-blue-600' 
                  : isDark ? 'bg-slate-600' : 'bg-slate-300'
              }`}
            >
              <span
                className={`inline-block h-4 w-4 transform rounded-full bg-white transition-transform ${
                  debugMode ? 'translate-x-6' : 'translate-x-1'
                }`}
              />
            </button>
          </div>
          <p className={`text-sm ${isDark ? 'text-slate-400' : 'text-slate-500'}`}>
            {settingsMessages.advanced.debugMode.description}
          </p>
        </div>

        <div className={`border-t pt-6 ${isDark ? 'border-slate-700' : 'border-slate-200'}`}>
          <h3 className={`text-lg font-medium mb-4 ${isDark ? 'text-white' : 'text-slate-900'}`}>{settingsMessages.advanced.dangerZone.title}</h3>
          <div className="p-4 bg-red-500/10 border border-red-500/30 rounded-lg">
            <div className="flex items-center justify-between">
              <div>
                <p className="text-sm text-red-400 font-medium">{settingsMessages.advanced.dangerZone.resetAllTitle}</p>
                <p className={`text-xs mt-1 ${isDark ? 'text-slate-400' : 'text-slate-500'}`}>
                  {settingsMessages.advanced.dangerZone.resetAllDescription}
                </p>
              </div>
              <Button
                variant="danger"
                size="sm"
                onClick={handleResetAll}
                isLoading={isResetting}
                disabled={isCacheDeletionBusy}
              >
                {settingsMessages.advanced.dangerZone.resetAction}
              </Button>
            </div>
          </div>
        </div>
      </div>
    </div>
  );
};
