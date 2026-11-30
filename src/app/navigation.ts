import { Activity, Box, Folder, Info, LayoutDashboard, Network, Settings } from 'lucide-react';

export const routes = [
  { to: '/', label: 'Overview', icon: LayoutDashboard },
  { to: '/workspace', label: 'Workspace', icon: Folder },
  { to: '/services', label: 'Services', icon: Network },
  { to: '/system', label: 'System', icon: Activity },
  { to: '/containers', label: 'Containers', icon: Box },
  { to: '/linux', label: 'Linux', icon: Info },
  { to: '/settings', label: 'Settings', icon: Settings },
] as const;

export type AppRoute = (typeof routes)[number]['to'];

export function usesSystemMonitor(path: string) {
  return path === '/' || path === '/system';
}
