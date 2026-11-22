import { Layers, Settings } from 'lucide-react';

export const routes = [
  { to: '/', label: 'Foundation', icon: Layers },
  { to: '/settings', label: 'Settings', icon: Settings },
] as const;

export type AppRoute = (typeof routes)[number]['to'];
