import { act } from 'react';
import { createRoot } from 'react-dom/client';
import { afterEach, expect, it, vi } from 'vitest';
import { WebConnection } from './WebConnection';

afterEach(() => { vi.unstubAllGlobals(); });

it('keeps the app unmounted until the browser authenticates and clears rejected codes', async () => {
  const fetch = vi.fn()
    .mockRejectedValueOnce(new TypeError('offline'))
    .mockResolvedValueOnce(new Response(null, { status: 401 }))
    .mockResolvedValueOnce(Response.json(null));
  vi.stubGlobal('fetch', fetch);
  const container = document.createElement('div');
  document.body.append(container);
  const root = createRoot(container);
  const Reader = vi.fn(() => <p>Reader</p>);
  try {
    await act(async () => root.render(<WebConnection><Reader /></WebConnection>));
    const input = container.querySelector('input')!;
    const submit = container.querySelector('button')!;
    const enter = async (value: string) => {
      await act(async () => {
        Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(input, value);
        input.dispatchEvent(new Event('input', { bubbles: true }));
      });
      await act(async () => submit.click());
    };
    expect(submit).toBeDisabled();
    expect(fetch).not.toHaveBeenCalled();
    await enter('offline-test');
    expect(container.querySelector('[role=alert]')).toHaveTextContent('연결할 수 없습니다');
    await enter('rejected-test');
    expect(container.querySelector('[role=alert]')).toHaveTextContent('접속 코드를 확인하세요');
    expect(input).toHaveValue('');
    expect(Reader).not.toHaveBeenCalled();
    await enter(' accepted-test ');
    expect(fetch).toHaveBeenLastCalledWith('/api', expect.objectContaining({
      headers: expect.objectContaining({ Authorization: 'Bearer accepted-test' }),
      body: JSON.stringify({ command: 'connect' }),
    }));
    expect(container.querySelector('input')).toBeNull();
    expect(container).toHaveTextContent('Reader');
  } finally {
    act(() => root.unmount());
    container.remove();
  }
});
