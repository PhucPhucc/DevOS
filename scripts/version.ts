import { resolve } from 'node:path';

export const SEMVER_RE = /^\d+\.\d+\.\d+$/;

export interface VersionFileContents {
  packageJson: string;
  tauriConf: string;
  cargoToml: string;
  cargoLock: string;
  pkgbuild: string;
}

export type VersionFileKey = keyof VersionFileContents;

export type VersionCheckResult =
  | { ok: true; version: string }
  | { ok: false; versions: Record<VersionFileKey, string>; message: string };

const FILE_LABELS: Record<VersionFileKey, string> = {
  packageJson: 'package.json',
  tauriConf: 'src-tauri/tauri.conf.json',
  cargoToml: 'src-tauri/Cargo.toml',
  cargoLock: 'src-tauri/Cargo.lock',
  pkgbuild: 'packaging/arch/PKGBUILD',
};

const FILE_PATHS: Record<VersionFileKey, string> = {
  packageJson: 'package.json',
  tauriConf: 'src-tauri/tauri.conf.json',
  cargoToml: 'src-tauri/Cargo.toml',
  cargoLock: 'src-tauri/Cargo.lock',
  pkgbuild: 'packaging/arch/PKGBUILD',
};

function assertSemver(version: string, label = 'version'): string {
  if (!SEMVER_RE.test(version)) {
    throw new Error(`Invalid ${label} "${version}"; expected X.Y.Z`);
  }
  return version;
}

export function computeNextVersion(current: string, target: string): string {
  assertSemver(current, 'current version');
  const [majorStr, minorStr, patchStr] = current.split('.');
  const major = Number(majorStr);
  const minor = Number(minorStr);
  const patch = Number(patchStr);

  if (target === 'patch') {
    return `${major}.${minor}.${patch + 1}`;
  }
  if (target === 'minor') {
    return `${major}.${minor + 1}.0`;
  }
  if (target === 'major') {
    return `${major + 1}.0.0`;
  }
  return assertSemver(target, 'target version');
}

export function extractPackageJsonVersion(content: string): string {
  const parsed: unknown = JSON.parse(content);
  if (
    typeof parsed !== 'object' ||
    parsed === null ||
    !('version' in parsed) ||
    typeof (parsed as { version: unknown }).version !== 'string'
  ) {
    throw new Error('Missing string "version" in package.json');
  }
  return (parsed as { version: string }).version;
}

export function extractTauriConfigVersion(content: string): string {
  const parsed: unknown = JSON.parse(content);
  if (
    typeof parsed !== 'object' ||
    parsed === null ||
    !('version' in parsed) ||
    typeof (parsed as { version: unknown }).version !== 'string'
  ) {
    throw new Error('Missing string "version" in src-tauri/tauri.conf.json');
  }
  return (parsed as { version: string }).version;
}

function getCargoPackageSectionBounds(content: string): { start: number; end: number } {
  const packageHeaderRe = /^\[package\]\s*$/m;
  const headerMatch = packageHeaderRe.exec(content);
  if (!headerMatch) {
    throw new Error('Missing [package] section in src-tauri/Cargo.toml');
  }
  const sectionStart = headerMatch.index + headerMatch[0].length;
  const rest = content.slice(sectionStart);
  const nextTableMatch = /^\[/m.exec(rest);
  const sectionEnd = nextTableMatch ? sectionStart + nextTableMatch.index : content.length;
  return { start: sectionStart, end: sectionEnd };
}

export function extractCargoTomlVersion(content: string): string {
  const { start, end } = getCargoPackageSectionBounds(content);
  const section = content.slice(start, end);
  const match = /^version\s*=\s*"([^"\r\n]+)"/m.exec(section);
  if (!match?.[1]) {
    throw new Error('Missing version in [package] section of src-tauri/Cargo.toml');
  }
  return match[1];
}

const CARGO_LOCK_DEVOS_RE =
  /(\[\[package\]\]\r?\nname\s*=\s*"devos"\r?\nversion\s*=\s*")([^"\r\n]+)(")/;

export function extractCargoLockDevosVersion(content: string): string {
  const match = CARGO_LOCK_DEVOS_RE.exec(content);
  if (!match?.[2]) {
    throw new Error('Missing [[package]] devos version in src-tauri/Cargo.lock');
  }
  return match[2];
}

export function extractPkgbuildVersion(content: string): string {
  const match = /^pkgver=([^\r\n]+)/m.exec(content);
  if (!match?.[1]) {
    throw new Error('Missing pkgver in packaging/arch/PKGBUILD');
  }
  return match[1].trim();
}

export function checkVersionsFromContents(files: VersionFileContents): VersionCheckResult {
  const versions: Record<VersionFileKey, string> = {
    packageJson: extractPackageJsonVersion(files.packageJson),
    tauriConf: extractTauriConfigVersion(files.tauriConf),
    cargoToml: extractCargoTomlVersion(files.cargoToml),
    cargoLock: extractCargoLockDevosVersion(files.cargoLock),
    pkgbuild: extractPkgbuildVersion(files.pkgbuild),
  };

  const invalidEntries = (Object.entries(versions) as Array<[VersionFileKey, string]>).filter(
    ([, value]) => !SEMVER_RE.test(value),
  );
  if (invalidEntries.length > 0) {
    const details = invalidEntries
      .map(([key, value]) => `${FILE_LABELS[key]}="${value}"`)
      .join(', ');
    return {
      ok: false,
      versions,
      message: `Invalid semver format (expected X.Y.Z): ${details}`,
    };
  }

  const expected = versions.packageJson;
  const mismatched = (Object.entries(versions) as Array<[VersionFileKey, string]>).filter(
    ([, value]) => value !== expected,
  );
  if (mismatched.length > 0) {
    const details = (Object.entries(versions) as Array<[VersionFileKey, string]>)
      .map(([key, value]) => `${FILE_LABELS[key]}=${value}`)
      .join(', ');
    return {
      ok: false,
      versions,
      message: `Version mismatch across release files: ${details}`,
    };
  }

  return { ok: true, version: expected };
}

function updateTopLevelJsonVersion(content: string, nextVersion: string, label: string): string {
  assertSemver(nextVersion, 'next version');
  const current =
    label === 'package.json'
      ? extractPackageJsonVersion(content)
      : extractTauriConfigVersion(content);
  const versionLineRe = /^(\s*"version"\s*:\s*")([^"\r\n]+)(")/m;
  const match = versionLineRe.exec(content);
  if (!match || match[2] !== current) {
    throw new Error(`Could not locate top-level "version" field in ${label}`);
  }
  const updated = content.replace(versionLineRe, `$1${nextVersion}$3`);
  const verified =
    label === 'package.json'
      ? extractPackageJsonVersion(updated)
      : extractTauriConfigVersion(updated);
  if (verified !== nextVersion) {
    throw new Error(`Failed to verify updated version in ${label}`);
  }
  return updated;
}

export function updatePackageJsonVersion(content: string, nextVersion: string): string {
  return updateTopLevelJsonVersion(content, nextVersion, 'package.json');
}

export function updateTauriConfigVersion(content: string, nextVersion: string): string {
  return updateTopLevelJsonVersion(content, nextVersion, 'src-tauri/tauri.conf.json');
}

export function updateCargoTomlVersion(content: string, nextVersion: string): string {
  assertSemver(nextVersion, 'next version');
  const { start, end } = getCargoPackageSectionBounds(content);
  const before = content.slice(0, start);
  const section = content.slice(start, end);
  const after = content.slice(end);
  const versionRe = /^(version\s*=\s*")([^"\r\n]+)(")/m;
  if (!versionRe.test(section)) {
    throw new Error('Missing version in [package] section of src-tauri/Cargo.toml');
  }
  const updatedSection = section.replace(versionRe, `$1${nextVersion}$3`);
  return `${before}${updatedSection}${after}`;
}

export function updateCargoLockDevosVersion(content: string, nextVersion: string): string {
  assertSemver(nextVersion, 'next version');
  if (!CARGO_LOCK_DEVOS_RE.test(content)) {
    throw new Error('Missing [[package]] devos version in src-tauri/Cargo.lock');
  }
  return content.replace(CARGO_LOCK_DEVOS_RE, `$1${nextVersion}$3`);
}

export function updatePkgbuildVersion(content: string, nextVersion: string): string {
  assertSemver(nextVersion, 'next version');
  const pkgverRe = /^(pkgver=)([^\r\n]+)/m;
  if (!pkgverRe.test(content)) {
    throw new Error('Missing pkgver in packaging/arch/PKGBUILD');
  }
  return content.replace(pkgverRe, `$1${nextVersion}`);
}

export function bumpVersionsInContents(
  files: VersionFileContents,
  target: string,
): { nextVersion: string; updated: VersionFileContents } {
  const check = checkVersionsFromContents(files);
  if (!check.ok) {
    throw new Error(check.message);
  }
  const nextVersion = computeNextVersion(check.version, target);
  const updated: VersionFileContents = {
    packageJson: updatePackageJsonVersion(files.packageJson, nextVersion),
    tauriConf: updateTauriConfigVersion(files.tauriConf, nextVersion),
    cargoToml: updateCargoTomlVersion(files.cargoToml, nextVersion),
    cargoLock: updateCargoLockDevosVersion(files.cargoLock, nextVersion),
    pkgbuild: updatePkgbuildVersion(files.pkgbuild, nextVersion),
  };
  const verified = checkVersionsFromContents(updated);
  if (!verified.ok || verified.version !== nextVersion) {
    throw new Error(verified.ok ? 'Version verification mismatch' : verified.message);
  }
  return { nextVersion, updated };
}

async function readRepoVersionFiles(rootDir: string): Promise<VersionFileContents> {
  const [packageJson, tauriConf, cargoToml, cargoLock, pkgbuild] = await Promise.all([
    Bun.file(resolve(rootDir, FILE_PATHS.packageJson)).text(),
    Bun.file(resolve(rootDir, FILE_PATHS.tauriConf)).text(),
    Bun.file(resolve(rootDir, FILE_PATHS.cargoToml)).text(),
    Bun.file(resolve(rootDir, FILE_PATHS.cargoLock)).text(),
    Bun.file(resolve(rootDir, FILE_PATHS.pkgbuild)).text(),
  ]);
  return { packageJson, tauriConf, cargoToml, cargoLock, pkgbuild };
}

async function writeRepoVersionFiles(
  rootDir: string,
  contents: VersionFileContents,
): Promise<void> {
  const entries = Object.entries(FILE_PATHS) as Array<[VersionFileKey, string]>;
  await Promise.all(
    entries.map(([key, relPath]) =>
      Bun.write(resolve(rootDir, relPath), contents[key].replace(/\r\n/g, '\n')),
    ),
  );
}

async function main(): Promise<void> {
  const rootDir = resolve(import.meta.dir, '..');
  const [command, arg] = Bun.argv.slice(2);

  if (command === 'check') {
    const files = await readRepoVersionFiles(rootDir);
    const result = checkVersionsFromContents(files);
    if (!result.ok) {
      console.error(result.message);
      process.exit(1);
    }
    process.stdout.write(`${result.version}\n`);
    return;
  }

  if (command === 'bump' && arg) {
    const files = await readRepoVersionFiles(rootDir);
    const { updated } = bumpVersionsInContents(files, arg);
    await writeRepoVersionFiles(rootDir, updated);
    const verify = checkVersionsFromContents(await readRepoVersionFiles(rootDir));
    if (!verify.ok) {
      console.error(verify.message);
      process.exit(1);
    }
    process.stdout.write(
      `Bumped DevOS version to ${verify.version} across all 5 release files.\n` +
        `Next steps: add a "## ${verify.version}" section to docs/CHANGELOG.md, commit, and push to main.\n`,
    );
    return;
  }

  console.error('Usage: bun scripts/version.ts <check | bump <patch|minor|major|X.Y.Z>>');
  process.exit(2);
}

if (import.meta.main) {
  await main();
}
