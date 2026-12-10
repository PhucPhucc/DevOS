import { expect, test } from 'bun:test';
import packageJson from '../package.json';
import productionConfig from '../src-tauri/tauri.conf.json';
import windowsConfig from '../src-tauri/tauri.windows.conf.json';
import developmentConfig from '../src-tauri/tauri.dev.conf.json';
import capability from '../src-tauri/capabilities/devos-main.json';
import viteConfig from '../vite.config';
import {
  SEMVER_RE,
  extractCargoLockDevosVersion,
  extractCargoTomlVersion,
  extractPkgbuildVersion,
} from '../scripts/version';

test('Tauri uses the strict Vite loopback URL only in development', () => {
  expect(viteConfig.server?.host).toBe('127.0.0.1');
  expect(viteConfig.server?.strictPort).toBe(true);
  expect(developmentConfig.build.devUrl).toBe(`http://127.0.0.1:${viteConfig.server?.port}`);
  expect(productionConfig.build).not.toHaveProperty('devUrl');
  expect(productionConfig.build.frontendDist).toBe('../dist');
});

test('development and production use separate app identifiers', () => {
  expect(productionConfig.identifier).toBe('io.github.phucphucc.devos');
  expect(developmentConfig.identifier).toBe(`${productionConfig.identifier}.dev`);
});

test('the main window starts hidden with the same canvas color as the webview UI', async () => {
  const canvas = (await Bun.file(new URL('../src/styles/app.css', import.meta.url)).text())
    .match(/--color-canvas:\s*(#[0-9a-f]{6})\s*;/i)?.[1];
  expect(canvas).toBeDefined();
  const main = productionConfig.app.windows.find((window) => window.label === 'main');
  expect(main?.create).toBe(false);
  expect(main?.visible).toBe(false);
  expect(main?.backgroundColor.toLowerCase()).toBe(canvas?.toLowerCase());
});

test('the workbench uses native decorations and the approved window geometry', () => {
  const main = productionConfig.app.windows.find((window) => window.label === 'main');
  expect(main).toMatchObject({ width: 1180, height: 760, minWidth: 900, minHeight: 600, decorations: true, resizable: true });
});

test('the selected capability grants only the declared commands to the main webview', () => {
  expect(productionConfig.app.security.capabilities).toEqual([capability.identifier]);
  expect(capability.local).toBe(true);
  expect(capability.webviews).toEqual(['main']);
  expect(capability).not.toHaveProperty('windows');
  expect(capability).not.toHaveProperty('remote');
  expect(capability.permissions).toEqual([
    'allow-get-capabilities', 'allow-get-settings', 'allow-update-settings',
    'allow-register-project', 'allow-list-projects', 'allow-reverify-project', 'allow-remove-project',
    'allow-get-git-status',
    'allow-list-editor-apps',
    'allow-open-editor-once',
    'allow-open-editor-and-remember',
    'allow-open-saved-editor',
    'allow-get-system-snapshot',
    'allow-set-system-monitoring',
    'allow-read-system-monitor',
    'allow-signal-system-process',
    'allow-watch-window-visibility',
    'allow-list-listeners',
    'allow-get-listener-counts',
    'allow-get-listener-processes',
    'allow-list-service-definitions',
    'allow-suggest-project-scripts',
    'allow-create-service-definition',
    'allow-update-service-definition',
    'allow-approve-service-definition',
    'allow-delete-service-definition',
    'allow-start-service',
    'allow-stop-service',
    'allow-force-stop-service',
    'allow-list-service-runs',
    'allow-get-service-run-logs',
    'allow-list-containers',
    'allow-get-container-details',
    'allow-container-action',
    'allow-get-container-logs',
    'allow-get-os-info',
    'allow-list-packages',
    'allow-list-units',
    'allow-user-unit-action',
    'allow-preview-config-change',
    'allow-list-config-backups',
    'allow-create-config-backup',
    'allow-preview-config-restore',
    'allow-restore-config-backup',
    'allow-list-profiles', 'allow-create-profile', 'allow-update-profile', 'allow-delete-profile',
    'allow-preview-profile', 'allow-run-profile', 'allow-get-profile-run', 'allow-cancel-profile',
  ]);
});

test('the development HTTP response sends its own CSP and production excludes dev sources', () => {
  const devCsp = developmentConfig.app.security.devCsp;
  const expectedViteCsp = process.platform === 'win32'
    ? devCsp.replace(
      "connect-src 'self' ipc: ws://127.0.0.1:1420;",
      "connect-src 'self' ipc: http://ipc.localhost ws://127.0.0.1:1420;",
    )
    : devCsp;
  const productionCsp = productionConfig.app.security.csp;
  const windowsProductionCsp = windowsConfig.app.security.csp;
  expect(viteConfig.server?.headers?.['Content-Security-Policy']).toBe(expectedViteCsp);
  expect(devCsp).toContain('ws://127.0.0.1:1420');
  expect(productionCsp).not.toContain('127.0.0.1');
  expect(productionCsp).not.toContain("'unsafe-inline'");
  expect(productionCsp).not.toContain('http://ipc.localhost');
  expect(productionCsp).toContain('connect-src ipc:;');
  expect(productionCsp).toContain("frame-src 'none'");
  expect(windowsProductionCsp).not.toContain('127.0.0.1');
  expect(windowsProductionCsp).not.toContain("'unsafe-inline'");
  expect(windowsProductionCsp).toContain('connect-src ipc: http://ipc.localhost;');
  expect(windowsProductionCsp).toContain("frame-src 'none'");
  expect(windowsConfig.bundle.icon).toContain('icons/icon.ico');
  expect(windowsConfig.bundle.windows.webviewInstallMode).toEqual({
    type: 'embedBootstrapper',
    silent: true,
  });
  expect(windowsConfig.bundle.windows.nsis.installMode).toBe('currentUser');
  expect(windowsConfig.bundle.windows.nsis.installerIcon).toBe('icons/icon.ico');
  expect(windowsConfig.bundle.windows.nsis.uninstallerIcon).toBe('icons/icon.ico');
});

test('embedded Windows application manifest omits XML declaration so tauri-winres spacing cannot break WinSxS', async () => {
  const buildRs = await Bun.file(new URL('../src-tauri/build.rs', import.meta.url)).text();
  expect(buildRs).toContain('<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">');
  expect(buildRs).toContain('Microsoft.Windows.Common-Controls');
  expect(buildRs).toContain('level="asInvoker" uiAccess="false"');
  expect(buildRs).not.toContain('<?xml');
});

test('desktop stylesheet enforces the type scale hierarchy and 11px minimum text floor', async () => {
  const css = await Bun.file(new URL('../src/styles/app.css', import.meta.url)).text();
  expect(css).toContain('h1 { font-size: 20px;');
  expect(css).toContain('h2 { font-size: 17px;');
  expect(css).toContain('.inspector-pane h2, .editor-picker h2, .services-info h2 { font-size: 18px;');
  expect(css).toContain('.workspace-row-name { font-size: 16px;');
  expect(css).toContain('.data-table-select {');
  expect(css).toContain('font-size: 15px;');
  expect(css).toContain('.primary-button:disabled, .primary-button[aria-disabled=\'true\'] {');
  expect(css).toContain('opacity: 1; background: var(--color-surface-elevated); border-color: var(--color-border); color: var(--color-muted);');
  expect(css).toContain('.subsystem-card .system-sample-feedback { min-block-size: 29px;');
  expect(css).not.toContain('font-size: 10px');
  expect(css).not.toContain('font-size: 13.5px');
});

test('production HTML build references no external network origins when built', async () => {
  const htmlFile = Bun.file(new URL('../dist/index.html', import.meta.url));
  if (!(await htmlFile.exists())) return;
  const html = await htmlFile.text();
  expect(html).not.toMatch(/\bhttps?:\/\//i);
});

test('release metadata, bundle license, and packaging scripts stay synchronized', async () => {
  const cargoToml = await Bun.file(new URL('../src-tauri/Cargo.toml', import.meta.url)).text();
  const cargoLock = await Bun.file(new URL('../src-tauri/Cargo.lock', import.meta.url)).text();
  const pkgbuild = await Bun.file(new URL('../packaging/arch/PKGBUILD', import.meta.url)).text();
  const winScript = await Bun.file(new URL('../scripts/package-windows.ps1', import.meta.url)).text();

  const cargoVersion = extractCargoTomlVersion(cargoToml);
  const cargoLockVersion = extractCargoLockDevosVersion(cargoLock);
  const archVersion = extractPkgbuildVersion(pkgbuild);

  expect(packageJson.version).toMatch(SEMVER_RE);
  expect(productionConfig.version).toBe(packageJson.version);
  expect(cargoVersion).toBe(packageJson.version);
  expect(cargoLockVersion).toBe(packageJson.version);
  expect(archVersion).toBe(packageJson.version);
  expect(productionConfig.bundle.publisher).toBe('PhucPhucc');
  expect(productionConfig.bundle.publisher).not.toBe('github');
  expect(productionConfig.bundle.license).toBe('LicenseRef-DevOS-Freeware');
  expect(productionConfig.bundle.linux.deb.depends).toEqual([
    'libwebkit2gtk-4.1-0',
    'libgtk-3-0',
    'libc6 (>= 2.39)',
  ]);
  expect(windowsConfig.bundle.shortDescription).not.toContain('(Windows Preview)');
  expect(winScript).toContain('DevOS_${version}_x64-setup.exe');
  expect(winScript).toContain('release-$version');
});
