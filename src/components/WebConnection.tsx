import { useState } from 'react';
import type { ReactNode } from 'react';
import { getMessages } from '../i18n';
import { useUIStore } from '../stores/uiStore';
import { connect } from '../platform/web';
import appIcon from '../assets/app-icon.png';
import { Button } from './common/Button';

export function WebConnection({ children }: { children: ReactNode }) {
  const [connected, setConnected] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const [code, setCode] = useState('');
  const language = useUIStore(state => state.language);
  const labels = getMessages(language).common.web;

  if (connected) return children;

  const submit = async () => {
    if (busy || !code.trim()) return;
    setBusy(true);
    setError('');
    try {
      if (await connect(code.trim())) setConnected(true);
      else setError(labels.invalid);
    } catch {
      setError(labels.unreachable);
    } finally {
      setCode('');
      setBusy(false);
    }
  };

  return (
    <main lang={language} className="min-h-dvh grid place-items-center bg-slate-950 text-slate-100 px-5 py-12">
      <form onSubmit={event => { event.preventDefault(); void submit(); }}
        className="w-full max-w-md rounded-2xl bg-slate-900 p-6 sm:p-9 shadow-xl border border-slate-800">
        <div className="flex items-center gap-3 text-lg font-semibold">
          <img alt="" src={appIcon} className="h-10 w-10 rounded-xl" />
          TransNovel
        </div>
        <h1 className="mt-8 text-2xl font-semibold tracking-tight">{labels.loginTitle}</h1>
        <p className="mt-3 text-sm leading-relaxed text-slate-300">{labels.loginHint}</p>
        <label className="mt-7 block text-sm font-medium" htmlFor="access-code">{labels.code}</label>
        <input type="password" id="access-code" autoComplete="off" required value={code}
          onChange={event => setCode(event.target.value)} disabled={busy}
          className="mt-2 w-full rounded-lg border border-slate-600 bg-slate-950 px-3 py-2.5 font-mono focus:outline-none focus:ring-2 focus:ring-blue-500" />
        {error && <p role="alert" className="mt-2 text-sm text-red-300">{error}</p>}
        <Button className="w-full mt-4" type="submit" disabled={!code.trim()} isLoading={busy}>{labels.connect}</Button>
        <p className="mt-6 border-t border-slate-800 pt-4 text-xs leading-relaxed text-slate-400">{labels.device}</p>
      </form>
    </main>
  );
}
