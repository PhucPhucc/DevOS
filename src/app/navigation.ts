import { Activity, Folder, Layers, Settings } from 'lucide-react';

export const routes = [
  { to: '/', label: 'Foundation', icon: Layers },
  { to: '/workspace', label: 'Workspace', icon: Folder },
  { to: '/system', label: 'System', icon: Activity },
  { to: '/settings', label: 'Settings', icon: Settings },
] as const;

export type AppRoute = (typeof routes)[number]['to'];
