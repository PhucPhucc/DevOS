import { expect, test } from 'bun:test';
import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { renderToStaticMarkup } from 'react-dom/server';
import { LinuxOverview, LinuxPackages } from '../src/features/linux/linux-page';
import { LinuxUnits, UnitActionNotice, UnitDetails } from '../src/features/linux/linux-units';
import { BackupHistory, DotfilePreviewContent, LinuxDotfiles, RestoreComparison, RestoreNotice } from '../src/features/linux/linux-dotfiles';
import type { PackageInventory, UnitInventory } from '../src/ipc/linux';

const sampledAt = '2026-11-29T09:00:00Z';

test('dotfile preview escapes text and identifies the source and checksum', () => {
  const html = renderToStaticMarkup(<DotfilePreviewContent preview={{
    path: '/home/test/.config/niri/config.kdl', sha256: 'a'.repeat(64), sizeBytes: 14,
    content: '<unsafe-markup>', redacted: true, truncated: true,
  }} />);
  expect(html).toContain('/home/test/.config/niri/config.kdl');
  expect(html).toContain('a'.repeat(64));
  expect(html).toContain('&lt;unsafe-markup&gt;');
  expect(html).not.toContain('<unsafe-markup>');
  expect(html).toContain('Detected secrets are hidden');
  expect(html).toContain('Preview shortened');
});

test('dotfile history distinguishes an empty list from saved metadata', () => {
  expect(renderToStaticMarkup(<BackupHistory backups={[]} />)).toContain('No backups yet');
  const html = renderToStaticMarkup(<BackupHistory backups={[{
    id: 'fixture', target: 'foot', originalPath: '/home/test/.config/foot/foot.ini',
    sha256: 'b'.repeat(64), sizeBytes: 14, createdAt: sampledAt,
  }]} />);
  expect(html).toContain('Dotfile backups');
  expect(html).toContain('/home/test/.config/foot/foot.ini');
  expect(html).toContain('2026-11-29 09:00:00 UTC');
});

test('restore preview compares current and backup and explains a missing target', () => {
  const baseline = { path: '/tmp/config/niri/config.kdl', sha256: 'a'.repeat(64), sizeBytes: 4, content: 'old', redacted: false, truncated: false };
  const current = { ...baseline, content: 'new' };
  const comparison = renderToStaticMarkup(<RestoreComparison preview={{ revision: 'preview', alreadyMatches: false, current, backup: baseline }} />);
  expect(comparison).toContain('DevOS will back up the current file');
  expect(comparison).toContain('>Current</button>');
  expect(comparison).toContain('>Backup</button>');
  expect(comparison).toContain('>new</pre>');
  const missing = renderToStaticMarkup(<RestoreComparison preview={{ revision: 'preview', alreadyMatches: false, current: null, backup: baseline }} />);
  expect(missing).toContain('Restore will recreate it.');
  expect(missing).toContain('>old</pre>');
});

test('unverified restore surfaces where the displaced file was preserved', () => {
  const html = renderToStaticMarkup(<RestoreNotice result={{ outcome: 'unverified', recoveryPath: '/tmp/fixture/recovery', safetyBackup: null }} />);
  expect(html).toContain('Restore could not be verified');
  expect(html).toContain('/tmp/fixture/recovery');
  expect(html).not.toContain('SHA-256 verified.');
});

test('Linux overview keeps kernel and architecture visible when distro data is denied', () => {
  const html = renderToStaticMarkup(<LinuxOverview info={{
    sampledAt, distribution: { status: 'unavailable', issue: 'permissionDenied' },
    kernelRelease: '7.3.4-200.fc44.x86_64', architecture: 'x86_64',
  }} />);
  expect(html).toContain('Distribution unavailable');
  expect(html).toContain('Permission denied.');
  expect(html).toContain('7.3.4-200.fc44.x86_64');
  expect(html).toContain('2026-11-29 09:00:00 UTC');
});

test('Linux package results differentiate partial data and genuinely empty sources', () => {
  const inventory: PackageInventory = {
    sampledAt,
    native: { source: 'rpm', reading: { status: 'unavailable', issue: 'sourceMissing' } },
    flatpakUser: { status: 'ready', packages: [{ name: 'org.example.App', architecture: 'x86_64', version: null, branch: 'stable' }] },
    flatpakSystem: { status: 'unavailable', issue: 'timedOut' },
  };
  const partial = renderToStaticMarkup(<LinuxPackages inventory={inventory} />);
  expect(partial).toContain('RPM unavailable');
  expect(partial).toContain('Flatpak (system) unavailable');
  expect(partial).toContain('The read timed out.');
  expect(partial).toContain('org.example.App');
  expect(partial).toContain('1 package from available sources');
  expect(partial).not.toContain('No installed packages');

  const empty = renderToStaticMarkup(<LinuxPackages inventory={{
    ...inventory, flatpakUser: { status: 'ready', packages: [] },
  }} />);
  expect(empty).toContain('No installed packages from available sources');
  const unavailable = renderToStaticMarkup(<LinuxPackages inventory={{
    ...inventory, flatpakUser: { status: 'unavailable', issue: 'permissionDenied' },
  }} />);
  expect(unavailable).toContain('Permission denied.');
  expect(unavailable).not.toContain('No installed packages');
});

test('Linux package inventory bounds the visible table and escapes package metadata', () => {
  const html = renderToStaticMarkup(<LinuxPackages inventory={{
    sampledAt,
    native: { source: 'dpkg', reading: { status: 'ready', packages: Array.from({ length: 101 }, (_, index) => ({
      name: `<package-${index}>`, version: '1-1', architecture: 'x86_64', branch: null,
    })) } },
    flatpakUser: { status: 'ready', packages: [] },
    flatpakSystem: { status: 'ready', packages: [] },
  }} />);
  expect(html).toContain('Page 1 of 2');
  expect(html).toContain('&lt;package-99&gt;');
  expect(html).not.toContain('&lt;package-100&gt;');
  expect(html).not.toContain('<package-99>');
  expect(html).toContain('value="dpkg"');
  expect(html).not.toContain('value="rpm"');
});

test('Linux package inventory shows unknown pacman architecture and an independent native source warning', () => {
  const inventory: PackageInventory = {
    sampledAt,
    native: {
      source: 'pacman',
      reading: { status: 'ready', packages: [{ name: 'fixture', version: '2-1', architecture: null, branch: null }] },
    },
    flatpakUser: { status: 'ready', packages: [] },
    flatpakSystem: { status: 'ready', packages: [] },
  };
  const arch = renderToStaticMarkup(<LinuxPackages inventory={inventory} />);
  expect(arch).toContain('value="pacman"');
  expect(arch).toContain('Unknown');
  expect(arch).not.toContain('value="rpm"');
  const unknown = renderToStaticMarkup(<LinuxPackages inventory={{ ...inventory, native: null }} />);
  expect(unknown).toContain('Native package source unavailable');
  expect(unknown).toContain('0 packages from available sources');
  expect(unknown).not.toContain('value="pacman"');
});

test('systemd unit inventory separates runtime from enablement and escapes descriptions', () => {
  const html = renderToStaticMarkup(<LinuxUnits scope="system" onScopeChange={() => {}} inventory={{
    sampledAt, runtimeIssue: null, unitFilesIssue: null, units: [
      { name: 'running.service', runtime: { description: '<sample>', loadState: 'loaded', activeState: 'active', subState: 'running' }, unitFileState: 'disabled' },
      { name: 'template@.service', runtime: null, unitFileState: 'static' },
      { name: 'session.scope', runtime: { description: '', loadState: 'loaded', activeState: 'active', subState: 'running' }, unitFileState: null },
    ],
  }} />);
  expect(html).toContain('value="system" selected=""');
  expect(html).toContain('&lt;sample&gt;');
  expect(html).toContain('data-column="active">active');
  expect(html).toContain('data-column="file">disabled');
  expect(html).toContain('data-column="load">Not loaded');
  expect(html).toContain('data-column="file">Not listed');
});

test('systemd shows partial data and distinguishes unavailable runtime states from unloaded units', () => {
  const inventory: UnitInventory = {
    sampledAt, runtimeIssue: 'permissionDenied', unitFilesIssue: null,
    units: [{ name: 'fixture.timer', runtime: null, unitFileState: 'enabled' }],
  };
  const partial = renderToStaticMarkup(<LinuxUnits scope="user" onScopeChange={() => {}} inventory={inventory} />);
  expect(partial).toContain('Runtime states unavailable');
  expect(partial).toContain('Permission denied.');
  expect(partial).toContain('1 unit from available data');
  expect(partial).toContain('data-column="load">Unknown');
  expect(partial).not.toContain('Not loaded');

  const waiting = renderToStaticMarkup(<LinuxUnits scope="user" onScopeChange={() => {}} />);
  expect(waiting).toContain('Unit scope');
  expect(waiting).not.toContain('No units');
  const empty = renderToStaticMarkup(<LinuxUnits scope="user" onScopeChange={() => {}} inventory={{
    ...inventory, runtimeIssue: null, units: [],
  }} />);
  expect(empty).toContain('No units from available data');
});

test('user service controls respect scope, runtime state, and pending actions', () => {
  const inventory: UnitInventory = { sampledAt, runtimeIssue: null, unitFilesIssue: null, units: [] };
  const unit = { name: 'demo.service', runtime: { description: '', loadState: 'loaded', activeState: 'active', subState: 'running' }, unitFileState: 'enabled' };
  const render = (scope: 'user' | 'system', entry = unit, actionsDisabled = false) => renderToStaticMarkup(
    <UnitDetails scope={scope} inventory={inventory} unit={entry} onAction={() => {}} actionsDisabled={actionsDisabled} />,
  );
  const active = render('user');
  expect(active).toContain('>Stop</button>');
  expect(active).toContain('>Restart</button>');
  expect(active).not.toContain('>Start</button>');
  expect(render('system')).not.toContain('User service actions');
  expect(render('user', { ...unit, name: 'demo.timer' })).not.toContain('User service actions');
  expect(render('user', { ...unit, runtime: { ...unit.runtime, activeState: 'inactive' } })).toContain('>Start</button>');
  expect(render('user', unit, true)).toContain('disabled="">Stop</button>');
});

test('user service action feedback distinguishes completion from queued or unknown jobs', () => {
  const request = { unitName: 'demo.service', action: 'restart' } as const;
  const queued = renderToStaticMarkup(<UnitActionNotice request={request} result={{ outcome: 'unconfirmed', queued: true }} />);
  expect(queued).toContain('systemd queued the job. Its completion could not be verified.');
  expect(queued).not.toContain('systemd job completed.');
  expect(renderToStaticMarkup(<UnitActionNotice request={request} result={{ outcome: 'unconfirmed', queued: false }} />)).toContain('Could not verify whether systemd received the job.');
  expect(renderToStaticMarkup(<UnitActionNotice request={request} result={{ outcome: 'completed' }} />)).toContain('systemd job completed.');
  expect(renderToStaticMarkup(<UnitActionNotice request={request} result={{ outcome: 'cancelled' }} />)).toContain('Cancelled.');
});

test('LinuxUnits and LinuxDotfiles render cleanly with action-clear and refresh callbacks', () => {
  const unitsHtml = renderToStaticMarkup(
    <LinuxUnits
      scope="user"
      onScopeChange={() => {}}
      onClearActionNotice={() => {}}
      inventory={{
        sampledAt,
        runtimeIssue: null,
        unitFilesIssue: null,
        units: [{
          name: 'demo.service',
          runtime: { description: 'Demo service', loadState: 'loaded', activeState: 'active', subState: 'running' },
          unitFileState: 'enabled',
        }],
      }}
    />,
  );
  expect(unitsHtml).toContain('demo.service');

  const client = new QueryClient();
  const dotfilesHtml = renderToStaticMarkup(
    <QueryClientProvider client={client}>
      <LinuxDotfiles
        visible
        refreshRef={{ current: null }}
        onPendingChange={() => {}}
        onCreated={async () => {}}
        backups={[{
          id: 'b1',
          target: 'niri',
          originalPath: '/home/test/.config/niri/config.kdl',
          sha256: 'c'.repeat(64),
          sizeBytes: 32,
          createdAt: sampledAt,
        }]}
      />
    </QueryClientProvider>,
  );
  expect(dotfilesHtml).toContain('Preview restore');
  expect(dotfilesHtml).toContain('/home/test/.config/niri/config.kdl');
  client.clear();
});
