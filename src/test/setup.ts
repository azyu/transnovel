/// <reference types="vitest/jsdom" />
import '@testing-library/jest-dom/vitest';
import { vi } from 'vitest';

vi.mock('../platform/runtime', () => ({ isWeb: false }));

// Node 26 exposes its own localStorage even without a storage file. Keep browser data per test environment.
vi.stubGlobal('localStorage', jsdom.window.localStorage);
vi.stubGlobal('Storage', jsdom.window.Storage);

(
  globalThis as typeof globalThis & {
    IS_REACT_ACT_ENVIRONMENT?: boolean;
  }
).IS_REACT_ACT_ENVIRONMENT = true;
