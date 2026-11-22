import { Folder, Layers, Settings } from 'lucide-react';

export const routes = [
  { to: '/', label: 'Foundation', icon: Layers },
  { to: '/workspace', label: 'Workspace', icon: Folder },
  { to: '/settings', label: 'Settings', icon: Settings },
] as const;

export type AppRoute = (typeof routes)[number]['to'];
