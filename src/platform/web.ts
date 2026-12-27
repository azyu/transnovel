import type { EventCallback } from '@tauri-apps/api/event';
import { readLocal, writeLocal } from '../utils/storage';

const events = new EventTarget();
const deviceKeys = ['ui_language', 'view_config'];
let accessCode = '';
let currentJob: string | null = null;

export async function webListen<T>(event: string, handler: EventCallback<T>) {
  const listener = (message: Event) => handler({
    event,
    id: 0,
    payload: (message as CustomEvent<T>).detail,
  });
  events.addEventListener(event, listener);
  return () => events.removeEventListener(event, listener);
}

async function post(code: string, body: Record<string, unknown>) {
  return fetch('/api', {
    method: 'POST',
    mode: 'same-origin',
    credentials: 'omit',
    redirect: 'error',
    headers: { 'Content-Type': 'application/json', Authorization: `Bearer ${code}` },
    body: JSON.stringify(body),
  });
}

export async function connect(code: string) {
  const response = await post(code, { command: 'connect' });
  if (!response.ok) return false;
  accessCode = code;
  return true;
}

async function readStream<T>(response: Response): Promise<T> {
  if (!response.body) throw new Error('서버 응답을 읽을 수 없습니다.');
  const reader = response.body.getReader();
  const decoder = new TextDecoder();
  let pending = '';
  try {
    for (;;) {
      const { done, value } = await reader.read();
      if (done) throw new Error('번역이 끝나기 전에 연결이 끊겼습니다.');
      pending += decoder.decode(value, { stream: true });
      const lines = pending.split('\n');
      pending = lines.pop()!;
      for (const line of lines) {
        if (!line.trim()) continue;
        const frame = JSON.parse(line);
        if ('error' in frame) throw new Error(frame.error);
        if ('result' in frame) return frame.result;
        events.dispatchEvent(new CustomEvent(frame.event, { detail: frame.payload }));
      }
    }
  } finally {
    await reader.cancel().catch(() => {});
  }
}

function download({ filename, content }: { filename: string; content: string }) {
  const url = URL.createObjectURL(new Blob([content], { type: 'application/octet-stream' }));
  const link = document.createElement('a');
  link.href = url;
  link.download = filename;
  document.body.append(link);
  link.click();
  link.remove();
  setTimeout(() => URL.revokeObjectURL(url), 30_000);
  return filename;
}

export async function webInvoke<T>(command: string, args: Record<string, unknown> = {}): Promise<T> {
  if (command === 'set_setting') {
    const { key, value } = args;
    if (typeof key !== 'string' || !deviceKeys.includes(key) || typeof value !== 'string') {
      throw new Error('데스크톱 앱에서 변경할 수 있는 설정입니다.');
    }
    writeLocal(`transnovel.${key}`, value);
    return undefined as T;
  }
  if (command === 'open_url') {
    const url = new URL(String(args.url));
    if (url.protocol === 'https:') window.open(url.href, '_blank', 'noopener,noreferrer');
    return undefined as T;
  }

  const streaming = command === 'translate_paragraphs_streaming' || command === 'start_batch_translation';
  const control = ['pause_translation', 'resume_translation', 'stop_translation'].includes(command);
  if (streaming) {
    if (currentJob) throw new Error('이미 번역을 진행 중입니다.');
    // randomUUID requires a secure context. getRandomValues works on private HTTP networks.
    currentJob = Array.from(crypto.getRandomValues(new Uint8Array(16)), b => b.toString(16).padStart(2, '0')).join('');
  }
  try {
    const response = await post(accessCode, {
      ...args,
      command: command === 'save_chapter_with_dialog' ? 'download_chapter' : command,
      ...(streaming || control ? { jobId: currentJob } : {}),
    });
    if (response.status === 401) {
      window.location.reload();
      throw new Error('접속 코드가 만료되었습니다.');
    }
    if (!response.ok) {
      const error = response.headers.get('content-type')?.startsWith('text/plain')
        ? await response.text() : '';
      throw new Error(error || `요청을 처리할 수 없습니다. (HTTP ${response.status})`);
    }
    if (streaming) return await readStream<T>(response);
    const result = await response.json();
    if (command === 'save_chapter_with_dialog') return download(result) as T;
    if (command === 'get_settings') {
      for (const key of deviceKeys) {
        const value = readLocal(`transnovel.${key}`);
        if (value !== null) result.push({ key, value });
      }
    }
    return result;
  } finally {
    if (streaming) currentJob = null;
  }
}
