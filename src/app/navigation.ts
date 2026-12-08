import { Activity, Box, ClipboardList, Folder, Info, LayoutDashboard, Network, Settings } from 'lucide-react';
import type { HostPlatform } from '../ipc/linux';

export const routes = [
  { to: '/', label: 'Overview', icon: LayoutDashboard, section: 'Workbench' },
  { to: '/workspace', label: 'Workspace', icon: Folder, section: 'Workbench' },
  { to: '/services', label: 'Services', icon: Network, section: 'Workbench' },
  { to: '/system', label: 'System', icon: Activity, section: 'Host & Runtime' },
  { to: '/containers', label: 'Containers', icon: Box, section: 'Host & Runtime' },
  { to: '/linux', label: 'Linux', icon: Info, section: 'Host & Runtime' },
  { to: '/profiles', label: 'Profiles', icon: ClipboardList, section: 'Automation' },
  { to: '/settings', label: 'Settings', icon: Settings, section: undefined },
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
