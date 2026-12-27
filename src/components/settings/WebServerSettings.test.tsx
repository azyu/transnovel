import { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { invoke } from '@tauri-apps/api/core';
import { WebServerSettings } from './WebServerSettings';

vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn() }));

describe('desktop web server controls', () => {
  let container: HTMLDivElement;
  let root: Root;
  const info = { bind: '0.0.0.0', listen: 9001, code: 'test-access' };
  const render = async () => {
    await act(async () => root.render(<WebServerSettings />));
  };

  beforeEach(() => {
    container = document.createElement('div');
    document.body.append(container);
    root = createRoot(container);
    vi.mocked(invoke).mockReset();
  });

  afterEach(() => {
    act(() => root.unmount());
    container.remove();
  });

  it('starts only on demand with loopback defaults and shows bind failures', async () => {
    vi.mocked(invoke).mockResolvedValueOnce(null).mockRejectedValueOnce('Port in use');
    await render();
    expect(invoke).toHaveBeenCalledTimes(1);
    expect(invoke).toHaveBeenCalledWith('web_server_status');
    await act(async () => container.querySelector('button')!.click());
    expect(invoke).toHaveBeenCalledWith('start_web_server', { bind: '127.0.0.1', listen: 8787 });
    expect(container.querySelector('[role=alert]')).toHaveTextContent('Port in use');
    expect(container.querySelector('input')).toBeEnabled();
  });

  it('shows the CLI listener, hides the code by default and stops the server', async () => {
    vi.mocked(invoke).mockResolvedValueOnce(info).mockResolvedValueOnce(null);
    await render();
    expect(container.querySelector('code')).toHaveTextContent('http://<컴퓨터 IP>:9001/');
    expect(container.querySelector('input[type=password]')).not.toHaveValue(info.code);
    const [stop, reveal] = container.querySelectorAll('button');
    await act(async () => reveal.click());
    expect(Array.from(container.querySelectorAll('input')).some(i => i.value === info.code)).toBe(true);
    await act(async () => stop.click());
    expect(invoke).toHaveBeenLastCalledWith('stop_web_server');
    expect(container.querySelector('code')).toBeNull();
    expect(container.querySelector('input')).toBeEnabled();
  });
});
