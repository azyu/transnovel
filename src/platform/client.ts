import { invoke as tauriInvoke } from '@tauri-apps/api/core';
import { listen as tauriListen } from '@tauri-apps/api/event';
import { isWeb } from './runtime';
import { webInvoke, webListen } from './web';

export const invoke: typeof webInvoke = isWeb ? webInvoke : tauriInvoke;
export const listen: typeof webListen = isWeb ? webListen : tauriListen;
