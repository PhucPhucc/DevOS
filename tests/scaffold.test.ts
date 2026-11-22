import { expect, test } from 'bun:test';
import productionConfig from '../src-tauri/tauri.conf.json';
import developmentConfig from '../src-tauri/tauri.dev.conf.json';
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
