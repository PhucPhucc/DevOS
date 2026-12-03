import { createHashHistory, createRootRoute, createRoute, createRouter } from '@tanstack/react-router';
import { ContainersPage } from '../features/containers/containers-page';
import { LinuxPage } from '../features/linux/linux-page';
import { ProfilesPage } from '../features/profiles/profiles-page';
import { OverviewPage } from '../features/overview/overview-page';
import { ServicesPage } from '../features/services/services-page';
import { SettingsPage } from '../features/settings/settings-page';
import { SystemPage } from '../features/system/system-page';
import { WorkspacePage } from '../features/workspace/workspace-page';
import { Shell } from './shell';

const root = createRootRoute({ component: Shell });
const overview = createRoute({ getParentRoute: () => root, path: '/', component: OverviewPage });
const settings = createRoute({ getParentRoute: () => root, path: '/settings', component: SettingsPage });
const workspace = createRoute({
  getParentRoute: () => root, path: '/workspace',
  validateSearch: (search: Record<string, unknown>): { project?: string } =>
    typeof search.project === 'string' ? { project: search.project } : {},
  component: WorkspaceRoute,
});
const system = createRoute({ getParentRoute: () => root, path: '/system', component: SystemPage });
const services = createRoute({ getParentRoute: () => root, path: '/services', component: ServicesPage });
const containers = createRoute({ getParentRoute: () => root, path: '/containers', component: ContainersPage });
const linux = createRoute({ getParentRoute: () => root, path: '/linux', component: LinuxPage });

const profiles = createRoute({ getParentRoute: () => root, path: '/profiles', component: ProfilesPage });

function WorkspaceRoute() {
  const { project } = workspace.useSearch();
  const navigate = workspace.useNavigate();
  return <WorkspacePage selectedProjectId={project}
    onSelectProject={(id) => void navigate({ search: { project: id }, replace: true })}
    onCloseInspector={() => void navigate({ search: {}, replace: true })} />;
}

export const router = createRouter({
  history: createHashHistory(),
  routeTree: root.addChildren([overview, workspace, services, system, containers, linux, profiles, settings]),
});

declare module '@tanstack/react-router' {
  interface Register {
    router: typeof router;
  }
}
