import { appendFile } from 'node:fs/promises';
import { resolve } from 'node:path';
import { SEMVER_RE } from './version';

export interface ReleaseNotesResult {
  hasChangelogSection: boolean;
  markdown: string;
}

function escapeRegExp(value: string): string {
  return value.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
}

export function extractChangelogSection(changelog: string, version: string): string | null {
  if (!SEMVER_RE.test(version)) {
    throw new Error(`Invalid version "${version}"; expected X.Y.Z`);
  }

  const lines = changelog.replace(/\r\n/g, '\n').split('\n');
  const headingRe = new RegExp(`^##\\s+${escapeRegExp(version)}(?:\\s+.*)?$`);

  const startIdx = lines.findIndex((line) => headingRe.test(line.trimEnd()));
  if (startIdx < 0) {
    return null;
  }

  let endIdx = lines.length;
  for (let i = startIdx + 1; i < lines.length; i += 1) {
    if (/^##\s+/.test(lines[i] ?? '')) {
      endIdx = i;
      break;
    }
  }

  const body = lines.slice(startIdx + 1, endIdx).join('\n').trim();
  return body.length > 0 ? body : null;
}

export function buildReleaseNotes(version: string, changelog: string): ReleaseNotesResult {
  if (!SEMVER_RE.test(version)) {
    throw new Error(`Invalid version "${version}"; expected X.Y.Z`);
  }

  const rpm = `DevOS-${version}-1.x86_64.rpm`;
  const deb = `DevOS_${version}_amd64.deb`;
  const arch = `devos-${version}-1-x86_64.pkg.tar.zst`;
  const win = `DevOS_${version}_x64-setup.exe`;

  const installersSection = [
    '## Installers',
    '',
    `- **Fedora / RHEL (RPM, x86_64)**: \`${rpm}\``,
    `- **Debian / Ubuntu (DEB, x86_64)**: \`${deb}\``,
    `- **Arch Linux (x86_64)**: \`${arch}\``,
    `- **Windows 11 (NSIS, x64)**: \`${win}\``,
    '- **Checksums**: `SHA256SUMS`',
    '',
    '### Checksum Verification',
    '',
    'Linux (`sha256sum`):',
    '```sh',
    'sha256sum --ignore-missing --check SHA256SUMS',
    '```',
    '',
    'Windows (PowerShell):',
    '```powershell',
    `Get-FileHash .\\${win} -Algorithm SHA256`,
    '```',
  ].join('\n');

  const changelogSection = extractChangelogSection(changelog, version);
  if (!changelogSection) {
    return {
      hasChangelogSection: false,
      markdown: installersSection,
    };
  }

  return {
    hasChangelogSection: true,
    markdown: `## What's Changed\n\n${changelogSection}\n\n${installersSection}`,
  };
}

function parseCliArgs(argv: string[]): {
  version: string;
  outPath?: string;
  githubOutputPath?: string;
} {
  const [version, ...rest] = argv;
  if (!version || !SEMVER_RE.test(version)) {
    throw new Error(
      'Usage: bun scripts/release-notes.ts <X.Y.Z> [--out <path>] [--github-output <path>]',
    );
  }

  let outPath: string | undefined;
  let githubOutputPath: string | undefined;

  for (let i = 0; i < rest.length; i += 1) {
    const flag = rest[i];
    const value = rest[i + 1];
    if (flag === '--out' && value) {
      outPath = value;
      i += 1;
    } else if (flag === '--github-output' && value) {
      githubOutputPath = value;
      i += 1;
    } else {
      throw new Error(`Unexpected argument: ${flag ?? ''}`);
    }
  }

  return { version, outPath, githubOutputPath };
}

async function main(): Promise<void> {
  const { version, outPath, githubOutputPath } = parseCliArgs(Bun.argv.slice(2));
  const rootDir = resolve(import.meta.dir, '..');
  const changelog = await Bun.file(resolve(rootDir, 'docs/CHANGELOG.md')).text();
  const result = buildReleaseNotes(version, changelog);

  if (outPath) {
    await Bun.write(resolve(process.cwd(), outPath), `${result.markdown}\n`);
  } else {
    process.stdout.write(`${result.markdown}\n`);
  }

  if (githubOutputPath) {
    await appendFile(
      resolve(process.cwd(), githubOutputPath),
      `has_changelog=${result.hasChangelogSection ? 'true' : 'false'}\n`,
    );
  }
}

if (import.meta.main) {
  await main();
}
