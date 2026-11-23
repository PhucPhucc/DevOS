export function bindWindowAttention(
  monitor: { setActive: (active: boolean) => void }, page: Document = document, window: Window = page.defaultView!,
) {
  const pause = () => monitor.setActive(false);
  const sync = () => monitor.setActive(page.visibilityState === 'visible' && page.hasFocus());
  page.addEventListener('visibilitychange', sync);
  window.addEventListener('focus', sync);
  window.addEventListener('blur', pause);
  window.addEventListener('pagehide', pause);
  window.addEventListener('pageshow', sync);
  sync();
  return () => {
    page.removeEventListener('visibilitychange', sync);
    window.removeEventListener('focus', sync);
    window.removeEventListener('blur', pause);
    window.removeEventListener('pagehide', pause);
    window.removeEventListener('pageshow', sync);
    pause();
  };
}
