import { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it } from 'vitest';
import { Button } from './Button';
import { useUIStore } from '../../stores/uiStore';

describe('Button', () => {
  let container: HTMLDivElement;
  let root: Root;

  beforeEach(() => {
    container = document.createElement('div');
    document.body.appendChild(container);
    root = createRoot(container);
    useUIStore.setState({ language: 'ko' });
  });

  afterEach(() => {
    act(() => root.unmount());
    container.remove();
  });

  it('exposes one localized loading announcement and hides its decorative spinner', async () => {
    await act(async () => {
      root.render(<Button isLoading>저장</Button>);
    });

    const button = container.querySelector('button');
    const spinner = container.querySelector('svg');
    const loadingLabel = container.querySelector('.sr-only');

    expect(button).toHaveAttribute('aria-busy', 'true');
    expect(loadingLabel?.textContent).toBe('불러오는 중');
    expect(spinner).toHaveAttribute('aria-hidden', 'true');
    expect(button?.textContent).toContain('저장');
  });

  const renderGhost = async (theme: 'light' | 'dark') => {
    useUIStore.setState({ theme });
    await act(async () => {
      root.render(<Button variant="ghost" disabled>취소</Button>);
    });
    return container.querySelector('button');
  };

  it('gives the ghost variant dark text and a light hover surface in the light theme', async () => {
    const button = await renderGhost('light');

    expect(button).toHaveClass(
      'text-slate-700', 'hover:bg-slate-200', 'hover:text-slate-900',
      'focus:ring-slate-500', 'focus:ring-offset-slate-50', 'disabled:opacity-50',
    );
    expect(button).not.toHaveClass('text-slate-300');
    expect(button).not.toHaveClass('hover:bg-slate-800');
    expect(button).not.toHaveClass('hover:text-white');
  });

  it('gives the ghost variant light text and a dark hover surface in the dark theme', async () => {
    const button = await renderGhost('dark');

    expect(button).toHaveClass(
      'text-slate-300', 'hover:bg-slate-800', 'hover:text-white',
      'focus:ring-slate-500', 'disabled:opacity-50',
    );
    expect(button).not.toHaveClass('text-slate-700');
    expect(button).not.toHaveClass('focus:ring-offset-slate-50');
  });

  it('restyles a mounted ghost button when the theme changes', async () => {
    const button = await renderGhost('dark');
    act(() => useUIStore.setState({ theme: 'light' }));

    expect(button).toHaveClass('text-slate-700');
    expect(button).not.toHaveClass('text-slate-300');
  });
});
