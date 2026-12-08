import { Fragment, useEffect, useRef, useState, type MouseEvent } from 'react';
import { useQuery } from '@tanstack/react-query';
import { Link, Outlet, useRouter, useRouterState } from '@tanstack/react-router';
import { PanelLeftClose, PanelLeftOpen } from 'lucide-react';
import appIcon from '../../src-tauri/icons/icon.png?no-inline';
import { ContainerProvider } from '../features/containers/container-provider';
import { ListenerProvider } from '../features/services/listener-provider';
import { SettingsProvider, useSettingsStorage } from '../features/settings/settings-storage';
import { SystemMonitorProvider } from '../features/system/system-provider';
import { getOsInfo, linuxOsQueryKey, type OsInfo } from '../ipc/linux';
import type { IpcError } from '../ipc/settings';
import { formatNavShortcutTitle, resolveRouteLabel, routes, usesSystemMonitor } from './navigation';
import { StatusBar } from './status-bar';
import { ToolbarProvider } from './toolbar-context';
import { observeWindowAttention, type WindowAttention } from './window-attention';

function restrictContextMenu(event: MouseEvent) {
  if (!(event.target instanceof Element)) return;
  const target = event.target;
  if (target.closest('input, textarea, .selectable, code, pre, td, dd, [role="alert"]')) return;

  const selection = window.getSelection();
  if (selection && !selection.isCollapsed && selection.rangeCount && selection.getRangeAt(0).intersectsNode(target)) return;
  event.preventDefault();
}

export function Shell() {
  return (
    <SettingsProvider>
      <ShellLayout />
    </SettingsProvider>
  );
}

function ShellLayout() {
  const { settings } = useSettingsStorage();
  const router = useRouter();
  const path = useRouterState({ select: (state) => state.location.pathname });
  const monitorRequested = usesSystemMonitor(path);
  const [collapsed, setCollapsed] = useState(false);
  const [attention, setAttention] = useState<WindowAttention>('hidden');
  const [shellVisible, setShellVisible] = useState(false);
  useEffect(() => observeWindowAttention((mode) => setShellVisible(mode !== 'hidden')), []);
  const osInfo = useQuery<OsInfo, IpcError>({
    queryKey: linuxOsQueryKey,
    queryFn: getOsInfo,
    enabled: shellVisible,
    networkMode: 'always',
    retry: false,
    staleTime: Infinity,
  });
  const platform = osInfo.data?.platform;
  const matchedRoute = routes.find(({ to }) => to === path);
  const title = matchedRoute ? resolveRouteLabel(matchedRoute, platform) : 'DevOS';
  const ToggleIcon = collapsed ? PanelLeftOpen : PanelLeftClose;
  const toggleLabel = collapsed ? 'Expand sidebar' : 'Collapse sidebar';
  const toggleSidebar = () => setCollapsed((value) => !value);
  const heading = useRef<HTMLDivElement>(null);
  const main = useRef<HTMLElement>(null);
  const content = useRef<HTMLDivElement>(null);
  useEffect(() => router.subscribe('onRendered', ({ fromLocation, pathChanged }) => {
    if (fromLocation && pathChanged) {
      content.current?.scrollTo(0, 0);
      heading.current?.querySelector<HTMLElement>('h1')?.focus();
    }
  }), [router]);

  useEffect(() => {
    function onShortcut(event: KeyboardEvent) {
      if (event.defaultPrevented || event.isComposing || event.repeat || event.altKey || event.metaKey || event.shiftKey) return;
      const digit = Number(event.key);
      if (event.ctrlKey && Number.isInteger(digit) && digit >= 1 && digit <= routes.length) {
        if (document.querySelector('dialog[open]')) return;
        event.preventDefault();
        void router.navigate({ to: routes[digit - 1].to });
      } else if (!event.ctrlKey && event.key === '/') {
        if (document.querySelector('dialog[open]') ||
          (event.target instanceof Element && event.target.closest('input, textarea, select, [contenteditable]'))) return;
        const search = main.current?.querySelector<HTMLInputElement>('input[data-view-search]:not(:disabled)');
        if (search) {
          event.preventDefault();
          search.focus();
        }
      }
    }
    window.addEventListener('keydown', onShortcut);
    return () => window.removeEventListener('keydown', onShortcut);
  }, [router]);

  return (
    <div className="app-shell" data-motion={settings.data?.motionPreference ?? 'system'}
      onContextMenu={import.meta.env.PROD ? restrictContextMenu : undefined}>
      <a className="skip-link" href="#main-content" onClick={(event) => {
        event.preventDefault();
        main.current?.focus();
      }}>Skip to content</a>
      <div className="workbench-body" data-collapsed={collapsed || undefined}>
        <aside className="sidebar">
          <div className="brand">
            <img className="brand-mark" src={appIcon} alt="" width={26} height={26} />
            <span className="brand-name">DevOS</span>
            <button type="button" className="button icon-button sidebar-toggle" title={toggleLabel}
              aria-label={toggleLabel} aria-expanded={!collapsed} aria-controls="primary-nav"
              onClick={toggleSidebar}>
              <ToggleIcon size={16} aria-hidden="true" />
            </button>
          </div>
          <nav id="primary-nav" className="primary-nav" aria-label="Primary">
            {routes.map((route, index) => {
              const label = resolveRouteLabel(route, platform);
              const Icon = route.icon;
              const showSection = Boolean(route.section) && (index === 0 || routes[index - 1].section !== route.section);
              return (
                <Fragment key={route.to}>
                  {showSection && <span className="nav-section-label" aria-hidden="true">{route.section}</span>}
                  <Link to={route.to} className={`nav-link${route.to === '/settings' ? ' settings-link' : ''}`}
                    activeOptions={{ exact: true }} title={formatNavShortcutTitle(label, index)} aria-label={label} aria-keyshortcuts={`Control+${index + 1}`}>
                    <Icon size={16} aria-hidden="true" />
                    <span className="nav-label">{label}</span>
                  </Link>
                </Fragment>
              );
            })}
          </nav>
        </aside>
        <div className="main-column">
          <ToolbarProvider title={title} path={path} platform={platform} attention={attention} toggleSidebar={toggleSidebar} focusRef={heading}>
            <main id="main-content" ref={main} className="main-content" tabIndex={-1}>
              <SystemMonitorProvider requested={monitorRequested} onAttention={setAttention}>
                <ListenerProvider requested={path === '/services'} onAttention={setAttention}>
                  <ContainerProvider requested={path === '/containers' && Boolean(settings.data?.dockerEnabled)} onAttention={setAttention}>
                    <div className="route-content" ref={content} data-view={path}>
                      <Outlet />
                    </div>
                  </ContainerProvider>
                </ListenerProvider>
              </SystemMonitorProvider>
            </main>
          </ToolbarProvider>
        </div>
      </div>
      <StatusBar polling={path === '/services' || (path === '/containers' && Boolean(settings.data?.dockerEnabled))} attention={attention} system={monitorRequested} />
    </div>
  );
}
