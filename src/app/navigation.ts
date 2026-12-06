import { Activity, Box, ClipboardList, Folder, Info, LayoutDashboard, Network, Settings } from 'lucide-react';
import type { HostPlatform } from '../ipc/linux';

export const routes = [
  { to: '/', label: 'Overview', icon: LayoutDashboard },
  { to: '/workspace', label: 'Workspace', icon: Folder },
  { to: '/services', label: 'Services', icon: Network },
  { to: '/system', label: 'System', icon: Activity },
  { to: '/containers', label: 'Containers', icon: Box },
  { to: '/linux', label: 'Linux', icon: Info },
  { to: '/profiles', label: 'Profiles', icon: ClipboardList },
  { to: '/settings', label: 'Settings', icon: Settings },
] as const;

export type AppRoute = (typeof routes)[number]['to'];

export function usesSystemMonitor(path: string) {
  return path === '/' || path === '/system';
}

export function formatNavShortcutTitle(label: string, index: number) {
  return `${label} (Ctrl+${index + 1})`;
}

export function resolveRouteLabel(route: { to: AppRoute; label: string }, platform?: HostPlatform): string {
  if (route.to === '/linux' && platform === 'windows') return 'Windows';
  return route.label;
}
