import '@testing-library/jest-dom/vitest';
import { vi } from 'vitest';

vi.mock('../platform/runtime', () => ({ isWeb: false }));

(
  globalThis as typeof globalThis & {
    IS_REACT_ACT_ENVIRONMENT?: boolean;
  }
).IS_REACT_ACT_ENVIRONMENT = true;
