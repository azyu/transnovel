import { describe, expect, it } from 'vitest';
import libRs from '../src-tauri/src/lib.rs?raw';

const sources = import.meta.glob<string>(['./**/*.{ts,tsx}', '!./**/*.test.{ts,tsx}'], {
  query: '?raw',
  import: 'default',
  eager: true,
});

const handlerBlock = libRs.match(/generate_handler!\[([\s\S]*?)^\s*\]\)/m)?.[1] ?? '';
const registeredCommands = new Set(
  Array.from(handlerBlock.matchAll(/commands::\w+::(\w+)/g), (match) => match[1]),
);

// `invoke('name', ...)`, `invoke<T>('name', ...)` and injected or guarded calls such as `invokeFn` and `resetSensitiveInvoke('name', ...)`.
const frontendCommands = new Set(
  Object.values(sources).flatMap((source) =>
    Array.from(source.matchAll(/[iI]nvoke(?:Fn)?(?:<[^()]*>)?\(\s*['"`]([a-z_]+)['"`]/g), (match) => match[1]),
  ),
);

describe('frontend IPC commands', () => {
  it('reads the command lists it compares', () => {
    // The last entries of the list, behind `#[cfg(desktop)]` attributes that contain a `]`.
    for (const command of ['web_server_status', 'start_web_server', 'stop_web_server']) {
      expect(registeredCommands, command).toContain(command);
    }
    for (const command of [
      'open_url', 'save_chapter_with_dialog', 'check_for_update', 'install_update',
      'mark_episode_viewed', 'refresh_watchlist', 'get_watchlist_episodes', 'move_watchlist_item',
      'prefetch_chapter_translation', 'web_server_status', 'start_web_server', 'stop_web_server',
    ]) {
      expect(frontendCommands, command).toContain(command);
    }
  });

  it('only invokes commands that lib.rs registers in generate_handler!', () => {
    const unregistered = [...frontendCommands].filter((command) => !registeredCommands.has(command));
    expect(unregistered).toEqual([]);
  });
});
