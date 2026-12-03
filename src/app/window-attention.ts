import { Channel, invoke } from '@tauri-apps/api/core';

export type WindowAttention = 'hidden' | 'focused' | 'unfocused';

const visibilityListeners = new Set<() => void>();
let subscribed = false;
let hiddenByWorkspace = false;

function subscribeToDesktopVisibility(change: () => void) {
  visibilityListeners.add(change);
  if (!subscribed) {
    subscribed = true;
    const onChange = new Channel<boolean>((hidden) => {
      hiddenByWorkspace = hidden === true;
      visibilityListeners.forEach((listener) => listener());
    });
    void invoke('watch_window_visibility', { onChange }).catch(() => {
      hiddenByWorkspace = false;
      visibilityListeners.forEach((listener) => listener());
    });
  }
  return () => visibilityListeners.delete(change);
}

export function observeWindowAttention(
  change: (mode: WindowAttention) => void, page: Document = document, window: Window = page.defaultView!,
) {
  let pageShown = true;
  const report = (focused: boolean) => {
    const visible = pageShown && page.visibilityState === 'visible'
      && (focused || page !== globalThis.document || !hiddenByWorkspace);
    change(visible ? (focused ? 'focused' : 'unfocused') : 'hidden');
  };
  const sync = () => report(page.hasFocus());
  const blur = () => report(false);
  const hide = () => {
    pageShown = false;
    change('hidden');
  };
  const show = () => {
    pageShown = true;
    sync();
  };
  page.addEventListener('visibilitychange', sync);
  window.addEventListener('focus', sync);
  window.addEventListener('blur', blur);
  window.addEventListener('pagehide', hide);
  window.addEventListener('pageshow', show);
  const stopDesktop = page === globalThis.document ? subscribeToDesktopVisibility(sync) : undefined;
  sync();
  return () => {
    page.removeEventListener('visibilitychange', sync);
    window.removeEventListener('focus', sync);
    window.removeEventListener('blur', blur);
    window.removeEventListener('pagehide', hide);
    window.removeEventListener('pageshow', show);
    stopDesktop?.();
    hide();
  };
}
