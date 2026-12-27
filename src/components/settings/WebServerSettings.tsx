import { useEffect, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { getMessages } from '../../i18n';
import { useUIStore } from '../../stores/uiStore';
import { Button } from '../common/Button';
import { Input } from '../common/Input';

interface ServerInfo {
  bind: string;
  listen: number;
  code: string;
}

export function WebServerSettings() {
  const language = useUIStore((state) => state.language);
  const isDark = useUIStore((state) => state.theme === 'dark');
  const showToast = useUIStore((state) => state.showToast);
  const labels = getMessages(language).common.web;
  const [server, setServer] = useState<ServerInfo | null>();
  const [bind, setBind] = useState('127.0.0.1');
  const [port, setPort] = useState('8787');
  const [visible, setVisible] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');

  useEffect(() => {
    let cancelled = false;
    void invoke<ServerInfo | null>('web_server_status').then((info) => {
      if (cancelled) return;
      setServer(info);
      if (info) {
        setBind(info.bind);
        setPort(String(info.listen));
      }
    }).catch(() => {
      // The mobile app does not register the desktop listener commands.
    });
    return () => { cancelled = true; };
  }, []);

  if (server === undefined) return null;

  const toggle = async () => {
    if (busy) return;
    setBusy(true);
    setError('');
    setVisible(false);
    try {
      if (server) {
        await invoke('stop_web_server');
        setServer(null);
      } else {
        const next = await invoke<ServerInfo>('start_web_server', { bind: bind.trim(), listen: Number(port) });
        setServer(next);
        setBind(next.bind);
        setPort(String(next.listen));
      }
    } catch (cause) {
      setError(String(cause));
    } finally {
      setBusy(false);
    }
  };

  const copy = async () => {
    if (!server) return;
    try {
      await navigator.clipboard.writeText(server.code);
      showToast(labels.copied);
    } catch {
      setError(labels.copyFailed);
    }
  };

  const wildcard = bind === '0.0.0.0' || bind === '::';
  const host = wildcard ? labels.hostPlaceholder : bind.includes(':') ? `[${bind}]` : bind;
  return (
    <section className={`rounded-xl border p-6 space-y-4 ${isDark ? 'bg-slate-800 border-slate-700' : 'bg-white border-slate-200'}`}>
      <div className="flex items-center gap-3">
        <h3 className="text-lg font-medium">{labels.title}</h3>
        {server && <span role="status" className={`text-xs font-semibold ${isDark ? 'text-emerald-400' : 'text-emerald-700'}`}>● {labels.running}</span>}
      </div>
      <p className="text-sm">{labels.description}</p>
      <form onSubmit={(event) => { event.preventDefault(); void toggle(); }}
        className="grid gap-3 sm:grid-cols-[minmax(0,1fr)_9rem_auto] items-end">
        <Input label={labels.bind} value={bind} disabled={busy || !!server} required spellCheck={false}
          onChange={event => setBind(event.target.value)} />
        <Input label={labels.port} type="number" value={port} disabled={busy || !!server} min={1} max={65535}
          required onChange={event => setPort(event.target.value)} />
        <Button type="submit" variant={server ? 'danger' : 'primary'} isLoading={busy}>
          {server ? labels.stop : labels.start}
        </Button>
      </form>
      {server ? (
        <div className={`space-y-3 rounded-lg p-4 ${isDark ? 'bg-slate-900/60' : 'bg-slate-50'}`}>
          <code className="select-all break-all">{`http://${host}:${port}/`}</code>
          {wildcard && <p className="text-sm">{labels.wildcard}</p>}
          <div className="flex flex-wrap items-end gap-2">
            <div className="grow min-w-0">
              <Input readOnly label={labels.code} type={visible ? 'text' : 'password'} autoComplete="off"
                className="font-mono select-all" value={visible ? server.code : '••••••••'} />
            </div>
            <Button variant="secondary" onClick={() => setVisible(!visible)}>{visible ? labels.hide : labels.reveal}</Button>
            <Button variant="secondary" onClick={() => void copy()}>{labels.copy}</Button>
          </div>
          <p className="text-sm">{labels.access}</p>
        </div>
      ) : <p className="text-sm">{labels.local} {labels.network}</p>}
      <p className={`text-sm ${isDark ? 'text-amber-300' : 'text-amber-800'}`}>{labels.warning}</p>
      {error && <p role="alert" className="text-sm text-red-500">{error}</p>}
    </section>
  );
}
