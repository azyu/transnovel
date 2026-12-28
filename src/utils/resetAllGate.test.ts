import { afterEach, describe, expect, it, vi } from 'vitest';
import {
  resumeAfterResetAll,
  runResetSensitive,
  suspendForResetAll,
} from './resetAllGate';

describe('reset-sensitive work', () => {
  afterEach(() => {
    resumeAfterResetAll();
  });

  it('waits for started work before the reset and refuses new work until it ends', async () => {
    let finish!: () => void;
    const started = runResetSensitive(
      () =>
        new Promise<void>((resolve) => {
          finish = resolve;
        }),
    );
    let drained = false;
    const suspended = suspendForResetAll().then(() => {
      drained = true;
    });
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(drained).toBe(false);

    const refused = vi.fn(async () => 'written');
    await expect(runResetSensitive(refused)).rejects.toThrow();
    expect(refused).not.toHaveBeenCalled();

    finish();
    await started;
    await suspended;
    expect(drained).toBe(true);

    resumeAfterResetAll();
    await expect(runResetSensitive(refused)).resolves.toBe('written');
  });

  it('waits for work that failed only after it settled', async () => {
    let fail!: (error: Error) => void;
    const started = runResetSensitive(
      () =>
        new Promise<void>((_resolve, reject) => {
          fail = reject;
        }),
    );
    let drained = false;
    const suspended = suspendForResetAll().then(() => {
      drained = true;
    });
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(drained).toBe(false);

    fail(new Error('network'));
    await expect(started).rejects.toThrow('network');
    await suspended;
    expect(drained).toBe(true);
  });
});
