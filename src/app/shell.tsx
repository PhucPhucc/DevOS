import { useEffect, useRef } from 'react';
import { Link, Outlet, useRouter, useRouterState } from '@tanstack/react-router';
import { Terminal } from 'lucide-react';
import { ListenerProvider } from '../features/services/listener-provider';
import { SettingsProvider, useSettingsStorage } from '../features/settings/settings-storage';
import { SystemMonitorProvider } from '../features/system/system-provider';
import { CommandPalette } from './command-palette';
import { routes } from './navigation';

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
  const main = useRef<HTMLElement>(null);
  useEffect(() => router.subscribe('onRendered', ({ fromLocation, pathChanged }) => {
    if (fromLocation && pathChanged) main.current?.querySelector('h1')?.focus();
  }), [router]);

  return (
    <div className="app-shell bg-canvas text-foreground" data-motion={settings.data?.motionPreference ?? 'system'}>
      <a className="skip-link" href="#main-content" onClick={(event) => {
        event.preventDefault();
        main.current?.focus();
      }}>Skip to content</a>
      <aside className="sidebar">
        <div className="brand">
          <span className="brand-mark"><Terminal size={18} aria-hidden="true" /></span>
          <span>DevOS</span>
        </div>
        <nav className="primary-nav" aria-label="Primary">
          {routes.map(({ to, label, icon: Icon }) => (
            <Link key={to} to={to} className="nav-link" activeOptions={{ exact: true }}>
              <Icon size={17} aria-hidden="true" />
              {label}
            </Link>
          ))}
        </nav>
      </aside>
      <div className="main-column">
        <header className="toolbar">
          <CommandPalette />
        </header>
        <main id="main-content" ref={main} className="main-content" tabIndex={-1}>
          <SystemMonitorProvider requested={path === '/system'}>
            <ListenerProvider requested={path === '/services'}>
              <div className="route-content" key={path}>
                <Outlet />
              </div>
            </ListenerProvider>
          </SystemMonitorProvider>
        </main>
      </div>
    </div>
  );
}
