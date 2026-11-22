import { createHashHistory, createRootRoute, createRoute, createRouter } from '@tanstack/react-router';
import { FoundationPage } from '../features/foundation/foundation-page';
import { SettingsPage } from '../features/settings/settings-page';
import { Shell } from './shell';

const root = createRootRoute({ component: Shell });
const foundation = createRoute({ getParentRoute: () => root, path: '/', component: FoundationPage });
const settings = createRoute({ getParentRoute: () => root, path: '/settings', component: SettingsPage });

export const router = createRouter({
  history: createHashHistory(),
  routeTree: root.addChildren([foundation, settings]),
});

declare module '@tanstack/react-router' {
  interface Register {
    router: typeof router;
  }
}
