/// <reference types="vitest/jsdom" />
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { getUrlHistory, saveUrlHistory } from '../utils/urlHistory';
import { connect, webInvoke, webListen } from './web';

beforeEach(() => {
  // Node 26 can shadow jsdom's localStorage with an unavailable file-backed store.
  vi.stubGlobal('localStorage', jsdom.window.localStorage);
  vi.stubGlobal('sessionStorage', jsdom.window.sessionStorage);
});

afterEach(() => {
  vi.restoreAllMocks();
  localStorage.clear();
  sessionStorage.clear();
  vi.unstubAllGlobals();
});

describe('browser transport', () => {
  it('authenticates with a header and keeps only device preferences in storage', async () => {
    const fetchMock = vi.fn(async () => Response.json([]));
    vi.stubGlobal('fetch', fetchMock);
    expect(await connect('test-access')).toBe(true);
    await webInvoke('set_setting', { key: 'ui_language', value: 'en' });
    await webInvoke('set_setting', { key: 'view_config', value: '{"fontSize":"22"}' });
    await expect(webInvoke('set_setting', { key: 'llm_providers', value: 'private' })).rejects.toThrow();
    const settings = await webInvoke('get_settings');
    expect(settings).toEqual([
      { key: 'ui_language', value: 'en' },
      { key: 'view_config', value: '{"fontSize":"22"}' },
    ]);
    expect(fetchMock).toHaveBeenCalledTimes(2);
    expect(fetchMock).toHaveBeenLastCalledWith('/api', expect.objectContaining({
      method: 'POST', redirect: 'error', credentials: 'omit', mode: 'same-origin',
      headers: expect.objectContaining({ Authorization: 'Bearer test-access' }),
      body: JSON.stringify({ command: 'get_settings' }),
    }));
    expect(Object.keys(localStorage).sort()).toEqual(['transnovel.ui_language', 'transnovel.view_config']);
    expect(sessionStorage.length).toBe(0);
  });

  it('decodes split UTF-8 paragraphs, routes events in order and controls only the current job', async () => {
    const sent: Array<{ command: string; jobId: string }> = [];
    let stream!: ReadableStreamDefaultController<Uint8Array>;
    const body = new ReadableStream<Uint8Array>({ start(controller) { stream = controller; } });
    vi.stubGlobal('fetch', vi.fn(async (_url: string, options: RequestInit) => {
      const request = JSON.parse(String(options.body));
      sent.push(request);
      return request.command === 'stop_translation' ? Response.json(null) : new Response(body);
    }));
    const events: unknown[] = [];
    const off = await webListen('translation-chunk', ({ payload }) => events.push(payload));
    const offComplete = await webListen('translation-complete', () => events.push('done'));
    const translation = webInvoke('translate_paragraphs_streaming', { request: {} });
    await expect(webInvoke('start_batch_translation')).rejects.toThrow();
    await webInvoke('stop_translation');
    expect(sent[0].jobId).toMatch(/^[0-9a-f]{32}$/);
    expect(sent[1].jobId).toBe(sent[0].jobId);
    const frames = [
      { event: 'translation-chunk', payload: { paragraph_id: 'p-1', text: '번역\n내용' } },
      { event: 'translation-complete', payload: { success: true } },
      { result: { translated: ['번역\n내용'] } },
    ];
    const bytes = new TextEncoder().encode('\n' + frames.map(frame => JSON.stringify(frame)).join('\n') + '\n');
    const split = bytes.findIndex(byte => byte >= 128) + 1;
    stream.enqueue(bytes.slice(0, split));
    stream.enqueue(bytes.slice(split));
    stream.close();
    expect(await translation).toEqual(frames[2].result);
    expect(events).toEqual([frames[0].payload, 'done']);
    off();
    offComplete();
  });

  it('reports truncated streams and permits a fresh job after failure', async () => {
    vi.stubGlobal('fetch', vi.fn()
      .mockResolvedValueOnce(new Response('{"result":'))
      .mockResolvedValueOnce(new Response('{"error":"서버 오류"}\n'))
      .mockResolvedValueOnce(new Response('{"result":null}\n')));
    await expect(webInvoke('start_batch_translation')).rejects.toThrow('연결');
    await expect(webInvoke('start_batch_translation')).rejects.toThrow('서버 오류');
    await expect(webInvoke('start_batch_translation')).resolves.toBeNull();
  });

  it('shows a safe server error and releases the job when the host is busy', async () => {
    vi.stubGlobal('fetch', vi.fn()
      .mockResolvedValueOnce(new Response('이미 다른 창에서 번역 중입니다.', { status: 409 }))
      .mockResolvedValueOnce(new Response('입력을 확인하세요.', { status: 422 }))
      .mockResolvedValueOnce(new Response('{"result":null}\n')));
    await expect(webInvoke('start_batch_translation')).rejects.toThrow('다른 창');
    await expect(webInvoke('start_batch_translation')).rejects.toThrow('입력');
    await expect(webInvoke('start_batch_translation')).resolves.toBeNull();
  });

  it('downloads a chapter without passing a local path to the host', async () => {
    vi.useFakeTimers();
    const fetchMock = vi.fn(async () => Response.json({ filename: '작품.txt', content: '본문' }));
    vi.stubGlobal('fetch', fetchMock);
    const create = vi.fn(() => 'blob:download');
    const revoke = vi.fn();
    vi.stubGlobal('URL', { createObjectURL: create, revokeObjectURL: revoke });
    const click = vi.spyOn(HTMLAnchorElement.prototype, 'click').mockImplementation(() => {});
    try {
      const request = { title: '작품', format: 'txt' };
      expect(await webInvoke('save_chapter_with_dialog', { request })).toBe('작품.txt');
      expect(fetchMock).toHaveBeenCalledWith('/api', expect.objectContaining({
        body: JSON.stringify({ request, command: 'download_chapter' }),
      }));
      expect(create).toHaveBeenCalledWith(expect.any(Blob));
      expect(click).toHaveBeenCalledOnce();
      vi.runAllTimers();
      expect(revoke).toHaveBeenCalledWith('blob:download');
    } finally {
      vi.useRealTimers();
    }
  });
});

describe('browser storage', () => {
  it('ignores malformed history and keeps the five most recent distinct URLs', () => {
    localStorage.setItem('test_history', '[null,{},{"url":"x","title":{}}, "legacy"]');
    expect(getUrlHistory('test_history')).toEqual([{ url: 'legacy' }]);
    for (const url of ['a', 'b', 'c', 'd', 'e', 'b']) saveUrlHistory('test_history', url);
    expect(getUrlHistory('test_history').map(item => item.url)).toEqual(['b', 'e', 'd', 'c', 'a']);
  });

  it('still works in memory when a browser blocks reads and writes', () => {
    const blocked = () => { throw new DOMException('Storage denied', 'SecurityError'); };
    vi.spyOn(jsdom.window.Storage.prototype, 'getItem').mockImplementation(blocked);
    vi.spyOn(jsdom.window.Storage.prototype, 'setItem').mockImplementation(blocked);
    saveUrlHistory('denied_history', 'https://example.com/');
    expect(getUrlHistory('denied_history')).toEqual([{ url: 'https://example.com/' }]);
  });
});
