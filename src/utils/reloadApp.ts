/** Reloads the window, so every store and screen reads the backend state again. */
export const reloadApp = (): void => {
  window.location.reload();
};
