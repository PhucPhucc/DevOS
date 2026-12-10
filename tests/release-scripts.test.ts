import { describe, expect, test } from 'bun:test';
import {
  bumpVersionsInContents,
  checkVersionsFromContents,
  computeNextVersion,
  extractCargoLockDevosVersion,
  extractCargoTomlVersion,
  updateCargoLockDevosVersion,
  updateCargoTomlVersion,
  type VersionFileContents,
} from '../scripts/version';
import { buildReleaseNotes, extractChangelogSection } from '../scripts/release-notes';

const SAMPLE_FILES: VersionFileContents = {
  packageJson: '{\n  "name": "devos",\n  "version": "0.7.0",\n  "private": true\n}\n',
  tauriConf: '{\n  "productName": "DevOS",\n  "version": "0.7.0",\n  "identifier": "io.github.phucphucc.devos"\n}\n',
  cargoToml: [
    '[package]',
    'name = "devos"',
    'version = "0.7.0"',
    'edition = "2024"',
    '',
    '[dependencies]',
    'serde = { version = "1", features = ["derive"] }',
    '',
  ].join('\n'),
  cargoLock: [
    'version = 4',
    '',
    '[[package]]',
    'name = "anyhow"',
    'version = "1.0.99"',
    '',
    '[[package]]',
    'name = "devos"',
    'version = "0.7.0"',
    'dependencies = [',
    ' "serde",',
    ']',
    '',
    '[[package]]',
    'name = "intel-gpu-perf"',
    'version = "0.1.0"',
    '',
  ].join('\n'),
  pkgbuild: "pkgname=devos\npkgver=0.7.0\npkgrel=1\narch=('x86_64')\n",
};

describe('version synchronization and bump helpers', () => {
  test('computeNextVersion increments patch, minor, major, and validates explicit versions', () => {
    expect(computeNextVersion('0.7.0', 'patch')).toBe('0.7.1');
    expect(computeNextVersion('0.7.5', 'minor')).toBe('0.8.0');
    expect(computeNextVersion('0.7.5', 'major')).toBe('1.0.0');
    expect(computeNextVersion('0.7.0', '1.2.3')).toBe('1.2.3');
    expect(() => computeNextVersion('0.7.0', '0.7.0-beta.1')).toThrow();
    expect(() => computeNextVersion('0.7.0', 'invalid')).toThrow();
  });

  test('checkVersionsFromContents detects synchronized and mismatched files', () => {
    expect(checkVersionsFromContents(SAMPLE_FILES)).toEqual({ ok: true, version: '0.7.0' });

    const cases: Array<[keyof VersionFileContents, string, string]> = [
      ['tauriConf', SAMPLE_FILES.tauriConf.replace('0.7.0', '0.7.1'), 'src-tauri/tauri.conf.json'],
      ['cargoToml', SAMPLE_FILES.cargoToml.replace('0.7.0', '0.7.1'), 'src-tauri/Cargo.toml'],
      ['cargoLock', SAMPLE_FILES.cargoLock.replace('0.7.0', '0.7.1'), 'src-tauri/Cargo.lock'],
      ['pkgbuild', SAMPLE_FILES.pkgbuild.replace('0.7.0', '0.7.1'), 'packaging/arch/PKGBUILD'],
    ];

    for (const [key, mutated, expectedLabel] of cases) {
      const result = checkVersionsFromContents({ ...SAMPLE_FILES, [key]: mutated });
      expect(result.ok).toBe(false);
      if (!result.ok) {
        expect(result.message).toContain(expectedLabel);
      }
    }
  });

  test('updateCargoTomlVersion and updateCargoLockDevosVersion only mutate DevOS package versions', () => {
    const updatedToml = updateCargoTomlVersion(SAMPLE_FILES.cargoToml, '0.8.0');
    expect(extractCargoTomlVersion(updatedToml)).toBe('0.8.0');
    expect(updatedToml).toContain('serde = { version = "1", features = ["derive"] }');

    const updatedLock = updateCargoLockDevosVersion(SAMPLE_FILES.cargoLock, '0.8.0');
    expect(extractCargoLockDevosVersion(updatedLock)).toBe('0.8.0');
    expect(updatedLock).toContain('name = "anyhow"\nversion = "1.0.99"');
    expect(updatedLock).toContain('name = "intel-gpu-perf"\nversion = "0.1.0"');
  });

  test('bumpVersionsInContents updates all 5 files synchronously', () => {
    const { nextVersion, updated } = bumpVersionsInContents(SAMPLE_FILES, 'minor');
    expect(nextVersion).toBe('0.8.0');
    expect(checkVersionsFromContents(updated)).toEqual({ ok: true, version: '0.8.0' });
  });
});

describe('release-notes generator', () => {
  test('extracts exact changelog section from docs/CHANGELOG.md without bleeding into previous releases', async () => {
    const changelog = await Bun.file(new URL('../docs/CHANGELOG.md', import.meta.url)).text();
    const section = extractChangelogSection(changelog, '0.7.0');
    expect(section).not.toBeNull();
    expect(section).toContain('Synchronized version `0.7.0`');
    expect(section).not.toContain('## 0.6.1');

    const notes = buildReleaseNotes('0.7.0', changelog);
    expect(notes.hasChangelogSection).toBe(true);
    expect(notes.markdown).toContain("## What's Changed");
    expect(notes.markdown).toContain('DevOS-0.7.0-1.x86_64.rpm');
    expect(notes.markdown).toContain('DevOS_0.7.0_amd64.deb');
    expect(notes.markdown).toContain('devos-0.7.0-1-x86_64.pkg.tar.zst');
    expect(notes.markdown).toContain('DevOS_0.7.0_x64-setup.exe');
    expect(notes.markdown).toContain('SHA256SUMS');
  });

  test('falls back cleanly when version is missing from changelog', () => {
    const notes = buildReleaseNotes('9.9.9', '# Changelog\n\n## 0.7.0\n\n- Something\n');
    expect(notes.hasChangelogSection).toBe(false);
    expect(notes.markdown).not.toContain("## What's Changed");
    expect(notes.markdown).toContain('DevOS-9.9.9-1.x86_64.rpm');
    expect(notes.markdown).toContain('DevOS_9.9.9_x64-setup.exe');
  });
});

describe('CI/CD workflow and Linux packaging script contracts', () => {
  test('package-linux.sh supports docker fallback after makepkg and podman', async () => {
    const script = await Bun.file(new URL('../scripts/package-linux.sh', import.meta.url)).text();
    const makepkgIdx = script.indexOf('if command -v makepkg');
    const podmanIdx = script.indexOf('elif command -v podman');
    const dockerIdx = script.indexOf('elif command -v docker');

    expect(makepkgIdx).toBeGreaterThan(-1);
    expect(podmanIdx).toBeGreaterThan(makepkgIdx);
    expect(dockerIdx).toBeGreaterThan(podmanIdx);
    expect(script).toContain('HOST_UID=$(id -u)');
    expect(script).toContain('chown "$HOST_UID:$HOST_GID" "/out/$PKG_NAME"');
  });

  test('ci-release.yml enforces least-privilege permissions, concurrency, checks, 4 installers, and SHA256SUMS', async () => {
    const workflow = await Bun.file(
      new URL('../.github/workflows/ci-release.yml', import.meta.url),
    ).text();

    expect(workflow).toContain('contents: read');
    expect(workflow).toContain('contents: write');
    expect(workflow).toContain("cancel-in-progress: ${{ github.event_name == 'pull_request' }}");
    expect(workflow).not.toMatch(/^\s+GITHUB_[A-Z0-9_]+:/m);
    expect(workflow).toContain('TARGET_REF: ${{ github.ref }}');
    expect(workflow).toContain('bun scripts/version.ts check');
    expect(workflow).toContain('DEVOS_ALLOW_ELEVATED_BUILD: "1"');
    expect(workflow).toContain('DevOS-${VERSION}-1.x86_64.rpm');
    expect(workflow).toContain('DevOS_${VERSION}_amd64.deb');
    expect(workflow).toContain('devos-${VERSION}-1-x86_64.pkg.tar.zst');
    expect(workflow).toContain('DevOS_${VERSION}_x64-setup.exe');
    expect(workflow).toContain('sha256sum --check SHA256SUMS');
    expect(workflow).toContain('gh release view "$TAG" --json isDraft');
    expect(workflow).toContain('gh release upload "$TAG" --clobber');
    expect(workflow).toContain('gh release edit "$TAG" --draft=false --latest');
    expect(workflow).toContain('gh "${gh_args[@]}"');
  });

  test('package-windows.ps1 computes SHA-256 via .NET without relying on Get-FileHash', async () => {
    const script = await Bun.file(new URL('../scripts/package-windows.ps1', import.meta.url)).text();
    expect(script).toContain('[System.Security.Cryptography.SHA256]::Create()');
    expect(script).not.toContain('Get-FileHash');
  });
});
