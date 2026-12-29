import { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { invoke } from '@tauri-apps/api/core';
import { ask, message } from '@tauri-apps/plugin-dialog';
import { SettingsPanel } from './SettingsPanel';
import { messages } from '../../i18n';
import { useUIStore } from '../../stores/uiStore';
import { useCacheDeletionStore } from '../../stores/cacheDeletionStore';
import { reloadApp } from '../../utils/reloadApp';
import { endResetAll, resumeAfterResetAll } from '../../utils/resetAllGate';

vi.mock('@tauri-apps/api/core', () => ({
  invoke: vi.fn(),
}));

vi.mock('@tauri-apps/plugin-dialog', () => ({
  ask: vi.fn(),
  message: vi.fn(async () => {}),
}));

vi.mock('../../utils/reloadApp', () => ({
  reloadApp: vi.fn(),
}));

vi.mock('./ApiLogsSettings', () => ({
  ApiLogsSettings: () => <div>API Logs Stub</div>,
}));

vi.mock('./AboutSettings', () => ({
  AboutSettings: () => <div>About Stub</div>,
}));

const STORED_SETTINGS = [
  { key: 'reset_revision', value: '123' },
  { key: 'system_prompt', value: 'stored prompt' },
  { key: 'view_config', value: '{}' },
  { key: 'llm_providers', value: '[]' },
  { key: 'llm_models', value: JSON.stringify([{ id: 'm-1', name: 'Model A', providerId: 'p-1', modelId: 'g' }]) },
];

const deferred = () => {
  let resolve!: () => void;
  let reject!: (reason: unknown) => void;
  const promise = new Promise<void>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
};

// Every settings tab stays mounted while hidden, and each can have a debounced save scheduled when
// the reset starts. Reset All must keep those saves, queued or in flight, from writing after the deletion.
describe('SettingsPanel reset with loaded settings tabs', () => {
  const invokeMock = vi.mocked(invoke);
  const askMock = vi.mocked(ask);
  let container: HTMLDivElement;
  let root: Root;
  let events: string[];
  let setSettingImpl: (key: string) => Promise<void>;
  let resetImpl: () => Promise<unknown>;
  let consoleErrorSpy: ReturnType<typeof vi.spyOn>;

  beforeEach(() => {
    vi.useFakeTimers();
    consoleErrorSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
    container = document.createElement('div');
    document.body.appendChild(container);
    root = createRoot(container);
    useUIStore.setState({ theme: 'dark', language: 'ko' });
    useCacheDeletionStore.setState({ isClearingAll: false, clearingNovelKey: null });
    events = [];
    setSettingImpl = async () => {};
    resetImpl = async () => 'completed';
    invokeMock.mockImplementation(async (command: string, args?: unknown) => {
      if (command === 'get_settings') return STORED_SETTINGS;
      if (command === 'get_cache_stats_detailed') {
        return { total_count: 0, total_hits: 0, by_novel: [] };
      }
      if (command === 'set_setting') {
        const key = (args as { key: string }).key;
        events.push(`set_setting:${key}`);
        return setSettingImpl(key);
      }
      if (command === 'reset_all') {
        events.push('reset_all');
        return resetImpl();
      }
      return undefined;
    });
  });

  afterEach(() => {
    act(() => {
      root.unmount();
    });
    container.remove();
    endResetAll();
    resumeAfterResetAll();
    consoleErrorSpy.mockRestore();
    vi.useRealTimers();
    vi.clearAllMocks();
  });

  const flush = async () => {
    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
  };

  const advance = async (ms: number) => {
    await act(async () => {
      await vi.advanceTimersByTimeAsync(ms);
    });
  };

  const renderLoadedPanel = async () => {
    await act(async () => {
      root.render(<SettingsPanel />);
    });
    await flush();
    // The LLM tab saves only after a user edit.
    await act(async () => {
      container.querySelector<HTMLButtonElement>('button[aria-labelledby="llm-streaming-heading"]')!.click();
    });
  };

  const buttonWithText = (text: string) => {
    const button = Array.from(container.querySelectorAll('button')).find(
      (candidate) => candidate.textContent?.trim() === text,
    );
    expect(button).toBeDefined();
    return button!;
  };

  const clickReset = async () => {
    await act(async () => {
      buttonWithText(messages.settings.tabs.advanced).click();
    });
    await act(async () => {
      buttonWithText(messages.settings.advanced.dangerZone.resetAction).click();
    });
    await flush();
  };

  const settingWritesAfterReset = () => events.slice(events.indexOf('reset_all') + 1);

  it('binds debounced saves to the reset revision read by each tab', async () => {
    await renderLoadedPanel();
    await advance(1_000);
    const saves = invokeMock.mock.calls.filter(([command]) => command === 'set_setting');
    expect(saves.map(([, args]) => (args as { key: string }).key)).toEqual(
      expect.arrayContaining(['use_streaming', 'system_prompt', 'view_config']),
    );
    for (const [, args] of saves) {
      expect(args).toMatchObject({ resetRevision: '123' });
    }
  });

  it('drops the queued tab saves once the reset deleted the data', async () => {
    askMock.mockResolvedValue(true);
    await renderLoadedPanel();

    await clickReset();
    await advance(2_000);

    expect(events.filter((event) => event === 'reset_all')).toHaveLength(1);
    expect(settingWritesAfterReset()).toEqual([]);
    expect(vi.mocked(reloadApp)).toHaveBeenCalledTimes(1);
  });

  it('sends the reset only after in-flight tab saves finished', async () => {
    askMock.mockResolvedValue(true);
    const inFlight: ReturnType<typeof deferred>[] = [];
    setSettingImpl = () => {
      const save = deferred();
      inFlight.push(save);
      return save.promise;
    };
    await renderLoadedPanel();
    await advance(600);
    expect(inFlight.length).toBeGreaterThan(0);

    await clickReset();
    expect(events).not.toContain('reset_all');

    for (const save of inFlight) save.resolve();
    await flush();
    expect(events.filter((event) => event === 'reset_all')).toHaveLength(1);
    await advance(2_000);
    expect(settingWritesAfterReset()).toEqual([]);
  });

  it('waits for every IPC of a tab save even after one of them failed', async () => {
    askMock.mockResolvedValue(true);
    const hanging = deferred();
    setSettingImpl = (key) => {
      if (key === 'use_streaming') return Promise.reject(new Error('disk full'));
      if (key === 'active_model_id') return hanging.promise;
      return Promise.resolve();
    };
    await renderLoadedPanel();
    await act(async () => {
      Array.from(container.querySelectorAll('button')).find((b) => b.textContent?.includes('Model A'))!.click();
    });
    await advance(600);
    expect(events).toEqual(expect.arrayContaining(['set_setting:use_streaming', 'set_setting:active_model_id']));

    await clickReset();
    expect(events).not.toContain('reset_all');

    hanging.resolve();
    await flush();
    expect(events.filter((event) => event === 'reset_all')).toHaveLength(1);
  });

  it('reports a busy reset as nothing deleted and writes the held saves', async () => {
    askMock.mockResolvedValue(true);
    resetImpl = async () => 'busy';
    await renderLoadedPanel();

    await clickReset();
    await advance(2_000);

    expect(vi.mocked(message)).toHaveBeenCalledWith(messages.settings.advanced.resetAllBusy, {
      title: messages.settings.advanced.resetAllFailedTitle,
      kind: 'warning',
    });
    expect(events).toContain('set_setting:system_prompt');
    expect(vi.mocked(reloadApp)).not.toHaveBeenCalled();
  });

  it('holds tab saves while the reset runs and writes them after a failure', async () => {
    askMock.mockResolvedValue(true);
    const reset = deferred();
    resetImpl = () => reset.promise;
    await renderLoadedPanel();

    await clickReset();
    expect(events).toEqual(['reset_all']);
    await advance(2_000);
    expect(events).toEqual(['reset_all']);

    reset.reject('credential store locked');
    await flush();
    await advance(0);
    expect(events).toContain('set_setting:system_prompt');
    expect(events).toContain('set_setting:view_config');
    expect(events).toContain('set_setting:use_streaming');
    expect(vi.mocked(reloadApp)).not.toHaveBeenCalled();
  });

  it('keeps tab saves when the reset is cancelled', async () => {
    askMock.mockResolvedValue(false);
    await renderLoadedPanel();

    await clickReset();
    await advance(2_000);

    expect(events).not.toContain('reset_all');
    expect(events).toContain('set_setting:system_prompt');
    expect(events).toContain('set_setting:view_config');
    expect(events).toContain('set_setting:use_streaming');
  });
});
