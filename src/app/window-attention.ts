export type WindowAttention = 'hidden' | 'focused' | 'unfocused';

export function observeWindowAttention(
  change: (mode: WindowAttention) => void, page: Document = document, window: Window = page.defaultView!,
) {
  let pageShown = true;
  const report = (focused: boolean) => {
    change(pageShown && page.visibilityState === 'visible' ? (focused ? 'focused' : 'unfocused') : 'hidden');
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
  sync();
  return () => {
    page.removeEventListener('visibilitychange', sync);
    window.removeEventListener('focus', sync);
    window.removeEventListener('blur', blur);
    window.removeEventListener('pagehide', hide);
    window.removeEventListener('pageshow', show);
    hide();
  };
}
