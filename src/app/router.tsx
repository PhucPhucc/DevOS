import { createHashHistory, createRootRoute, createRoute, createRouter } from '@tanstack/react-router';
import { FoundationPage } from '../features/foundation/foundation-page';
import { ServicesPage } from '../features/services/services-page';
import { SettingsPage } from '../features/settings/settings-page';
import { SystemPage } from '../features/system/system-page';
import { WorkspacePage } from '../features/workspace/workspace-page';
import { Shell } from './shell';

const root = createRootRoute({ component: Shell });
const foundation = createRoute({ getParentRoute: () => root, path: '/', component: FoundationPage });
const settings = createRoute({ getParentRoute: () => root, path: '/settings', component: SettingsPage });
const workspace = createRoute({ getParentRoute: () => root, path: '/workspace', component: WorkspacePage });
const system = createRoute({ getParentRoute: () => root, path: '/system', component: SystemPage });
const services = createRoute({ getParentRoute: () => root, path: '/services', component: ServicesPage });

export const router = createRouter({
  history: createHashHistory(),
  routeTree: root.addChildren([foundation, workspace, services, system, settings]),
});

declare module '@tanstack/react-router' {
  interface Register {
    router: typeof router;
  }
}
