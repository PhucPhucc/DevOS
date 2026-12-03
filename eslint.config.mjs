import js from '@eslint/js';
import { defineConfig, globalIgnores } from 'eslint/config';
import tseslint from 'typescript-eslint';

export default defineConfig(
  globalIgnores(['dist/', 'src-tauri/target/', 'src-tauri/gen/schemas/', '.agents/', '.codex/', 'graphify-out/']),
  js.configs.recommended,
  tseslint.configs.recommended,
);
