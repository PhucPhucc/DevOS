import { expect, test } from 'bun:test';
import productionConfig from '../src-tauri/tauri.conf.json';
import developmentConfig from '../src-tauri/tauri.dev.conf.json';
import capability from '../src-tauri/capabilities/devos-main.json';
import viteConfig from '../vite.config';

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

test('the selected capability grants only Settings and Workspace commands to the main webview', () => {
  expect(productionConfig.app.security.capabilities).toEqual([capability.identifier]);
  expect(capability.local).toBe(true);
  expect(capability.webviews).toEqual(['main']);
  expect(capability).not.toHaveProperty('windows');
  expect(capability).not.toHaveProperty('remote');
  expect(capability.permissions).toEqual([
    'allow-get-capabilities', 'allow-get-settings', 'allow-update-settings',
    'allow-register-project', 'allow-list-projects', 'allow-remove-project',
    'allow-get-git-status',
    'allow-list-editor-apps',
    'allow-open-editor-once',
    'allow-open-editor-and-remember',
    'allow-open-saved-editor',
  ]);
});

test('the development HTTP response sends its own CSP and production excludes dev sources', () => {
  const devCsp = developmentConfig.app.security.devCsp;
  const productionCsp = productionConfig.app.security.csp;
  expect(viteConfig.server?.headers?.['Content-Security-Policy']).toBe(devCsp);
  expect(devCsp).toContain('ws://127.0.0.1:1420');
  expect(productionCsp).not.toContain('127.0.0.1');
  expect(productionCsp).not.toContain("'unsafe-inline'");
  expect(productionCsp).toContain('connect-src ipc:;');
  expect(productionCsp).toContain("frame-src 'none'");
});
