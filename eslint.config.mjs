import js from '@eslint/js';
import { defineConfig, globalIgnores } from 'eslint/config';
import tseslint from 'typescript-eslint';

export default defineConfig(
  globalIgnores(['dist/', 'src-tauri/target/', 'src-tauri/gen/schemas/']),
  js.configs.recommended,
  tseslint.configs.recommended,
);
