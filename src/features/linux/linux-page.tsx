import { useMutation, useQuery } from '@tanstack/react-query';
import { useEffect, useMemo, useRef, useState } from 'react';
import { ToolbarSlot } from '../../app/toolbar-context';
import { observeWindowAttention } from '../../app/window-attention';
import { CapabilityBanner } from '../../components/ui/capability-banner';
import { DataTable, type DataColumn } from '../../components/ui/data-table';
import { EmptyState } from '../../components/ui/empty-state';
import { ErrorState } from '../../components/ui/error-state';
import { FilterBar } from '../../components/ui/filter-bar';
import { RefreshButton } from '../../components/ui/refresh-button';
import { getOsInfo, linuxOsQueryKey, listConfigBackups, listPackages, listUnits, userUnitAction, type ConfigBackup, type InstalledPackage, type OsInfo, type PackageInventory, type PackageReading, type PackageSource, type UnitInventory, type UnitScope, type UserUnitActionRequest, type UserUnitActionResult, type WindowsFeatureState, type WslStatus } from '../../ipc/linux';
import type { IpcError } from '../../ipc/settings';
import { InventoryPages, SampleTime, inventoryPageSize, issueLabels } from './inventory-display';
import { LinuxUnits } from './linux-units';
import { LinuxDotfiles, PortableDotfileBackups } from './linux-dotfiles';

const sourceLabels = {
  rpm: 'RPM',
  dpkg: 'dpkg',
  pacman: 'pacman',
  flatpakUser: 'Flatpak (user)',
  flatpakSystem: 'Flatpak (system)',
  winUser: 'Current user',
  winSystem64: 'System (x64)',
  winSystem32: 'System (x86)',
} satisfies Record<PackageSource, string>;

const featureStateLabels: Record<WindowsFeatureState, string> = {
  enabled: 'Enabled',
  disabled: 'Disabled',
  unknown: 'Unknown',
};

const wslStatusLabels: Record<WslStatus, string> = {
  configured: 'Configured',
  installed: 'Installed',
  notInstalled: 'Not installed',
};

type PackageRow = InstalledPackage & { source: PackageSource };

function packageColumns(isWindows: boolean): DataColumn<PackageRow>[] {
  return [
    { id: 'name', label: 'Name', render: (row) => <span className="selectable">{row.name}</span> },
    { id: 'version', label: 'Version', render: (row) => row.version ?? 'Unknown' },
    { id: 'architecture', label: 'Architecture', render: (row) => row.architecture ?? 'Unknown' },
    { id: 'branch', label: isWindows ? 'Publisher' : 'Branch', render: (row) => row.branch ?? '—' },
    { id: 'source', label: 'Source', render: (row) => sourceLabels[row.source] },
  ];
}

const queryDefaults = {
  networkMode: 'always',
  retry: false,
  staleTime: Infinity,
  gcTime: 0,
} as const;

function useUnitInventory(scope: UnitScope, enabled: boolean) {
  return useQuery<UnitInventory, IpcError>({
    ...queryDefaults, queryKey: ['linux', 'units', scope], queryFn: () => listUnits(scope), enabled,
  });
}

const loading = {
  overview: 'Reading OS information…',
  packages: 'Reading installed packages…',
  units: 'Reading systemd units…',
  dotfiles: 'Reading backup history…',
};

export function LinuxPage() {
  const [view, setView] = useState<keyof typeof loading>('overview');
  const [scope, setScope] = useState<UnitScope>('user');
  const [visible, setVisible] = useState(false);
  const [dotfilesPending, setDotfilesPending] = useState(false);
  const dotfilesRefresh = useRef<(() => Promise<unknown>) | null>(null);
  useEffect(() => observeWindowAttention((mode) => setVisible(mode !== 'hidden')), []);
  const os = useQuery<OsInfo, IpcError>({
    networkMode: 'always',
    retry: false,
    staleTime: Infinity,
    queryKey: linuxOsQueryKey,
    queryFn: getOsInfo,
    enabled: visible,
  });
  const platform = os.data?.platform;
  const isWindows = platform === 'windows';
  const packages = useQuery<PackageInventory, IpcError>({
    ...queryDefaults, queryKey: ['linux', 'packages'], queryFn: listPackages, enabled: visible && view === 'packages',
  });
  const userUnits = useUnitInventory('user', visible && view === 'units' && scope === 'user');
  const systemUnits = useUnitInventory('system', visible && view === 'units' && scope === 'system');
  const backups = useQuery<ConfigBackup[], IpcError>({
    ...queryDefaults, queryKey: ['linux', 'config-backups'], queryFn: listConfigBackups,
    enabled: visible && (view === 'dotfiles' || isWindows),
  });
  const unitAction = useMutation<UserUnitActionResult, IpcError, UserUnitActionRequest>({
    mutationFn: userUnitAction,
    onSettled: () => userUnits.refetch({ cancelRefetch: false }),
  });
  const hasPortableBackups = Boolean(backups.data && backups.data.length > 0);
  const activeView: keyof typeof loading = isWindows && view === 'dotfiles' && !hasPortableBackups ? 'overview' : view;
  const units = scope === 'user' ? userUnits : systemUnits;
  const active = { overview: os, packages, units, dotfiles: backups }[activeView];
  const loadingMessage = activeView === 'units' && isWindows ? 'Reading Windows services…' : loading[activeView];

  function selectView(next: keyof typeof loading) {
    if (next !== view && !unitAction.isPending) unitAction.reset();
    setView(next);
  }

  return (
    <>
      <ToolbarSlot title={isWindows ? 'Windows' : 'Linux'}>
        <RefreshButton onRefresh={() => activeView === 'dotfiles'
          ? (isWindows
            ? backups.refetch({ cancelRefetch: false })
            : Promise.all([
              backups.refetch({ cancelRefetch: false }),
              dotfilesRefresh.current ? dotfilesRefresh.current() : Promise.resolve(),
            ]))
          : active.refetch({ cancelRefetch: false })}
          aria-disabled={!visible || active.isFetching || (!isWindows && activeView === 'units' && scope === 'user' && unitAction.isPending) || (!isWindows && activeView === 'dotfiles' && dotfilesPending)} />
      </ToolbarSlot>
      <div className="linux-views" role="group" aria-label={isWindows ? 'Windows views' : 'Linux views'}>
        <button type="button" className="button secondary-button" aria-pressed={activeView === 'overview'}
          onClick={() => selectView('overview')}>Overview</button>
        <button type="button" className="button secondary-button" aria-pressed={activeView === 'packages'}
          onClick={() => selectView('packages')}>Packages</button>
        <button type="button" className="button secondary-button" aria-pressed={activeView === 'units'}
          onClick={() => selectView('units')}>{isWindows ? 'Services' : 'Units'}</button>
        {(!isWindows || hasPortableBackups) && (
          <button type="button" className="button secondary-button" aria-pressed={activeView === 'dotfiles'}
            onClick={() => selectView('dotfiles')}>{isWindows ? 'Dotfile backups' : 'Dotfiles'}</button>
        )}
      </div>
      {active.isError && (active.data ? (
        <CapabilityBanner title="Stale" tone="warning"
          detail={`${active.error.message} Showing the last available sample.`} />
      ) : <ErrorState message={active.error.message} />)}
      {active.isPending && <div className="linux-inventory-status" role="status">{loadingMessage}</div>}
      {activeView === 'overview' && os.data && <LinuxOverview info={os.data} />}
      {activeView === 'packages' && packages.data && <LinuxPackages inventory={packages.data} />}
      {activeView === 'units' && <LinuxUnits platform={platform} scope={scope}
        onScopeChange={(next) => { if (!unitAction.isPending) unitAction.reset(); setScope(next); }}
        onClearActionNotice={() => { if (!unitAction.isPending) unitAction.reset(); }}
        inventory={units.data}
        actionsDisabled={!visible || units.isFetching || units.isError}
        actionPending={unitAction.isPending} actionRequest={unitAction.variables}
        actionResult={unitAction.data} actionError={unitAction.error?.message}
        onAction={(request) => unitAction.mutate(request)} />}
      {activeView === 'dotfiles' && (isWindows
        ? (backups.data && <PortableDotfileBackups backups={backups.data} />)
        : <LinuxDotfiles visible={visible} backups={backups.data}
          refreshRef={dotfilesRefresh} onPendingChange={setDotfilesPending}
          onCreated={() => backups.refetch()} />)}
    </>
  );
}

export function LinuxOverview({ info }: { info: OsInfo }) {
  const distribution = info.distribution;
  const isWindows = info.platform === 'windows';
  const env = info.windowsEnvironment;
  return (
    <section className="linux-overview" aria-label="Operating system information">
      <dl className="linux-os-fields">
        <dt>{isWindows ? 'Edition' : 'Distribution'}</dt>
        <dd>{distribution.status === 'ready' ? distribution.name : 'Unknown'}</dd>
        <dt>{isWindows ? 'Edition ID' : 'Distribution ID'}</dt>
        <dd>{distribution.status === 'ready' ? distribution.id ?? 'Unknown' : 'Unknown'}</dd>
        <dt>{isWindows ? 'Feature update' : 'Distribution version'}</dt>
        <dd>{distribution.status === 'ready' ? distribution.versionId ?? 'Unknown' : 'Unknown'}</dd>
        <dt>{isWindows ? 'OS build' : 'Kernel'}</dt>
        <dd>{info.kernelRelease ?? 'Unknown'}</dd>
        <dt>Architecture</dt>
        <dd>{info.architecture ?? 'Unknown'}</dd>
      </dl>
      {distribution.status === 'unavailable' && <CapabilityBanner
        title={isWindows ? 'Windows edition unavailable' : 'Distribution unavailable'}
        detail={issueLabels[distribution.issue]} tone="warning" />}
      {isWindows && env && (
        <div className="linux-dev-env">
          <h2>Developer environment</h2>
          <dl className="linux-os-fields linux-env-fields">
            <dt>Developer Mode</dt><dd>{featureStateLabels[env.developerMode]}</dd>
            <dt>Win32 long paths</dt><dd>{featureStateLabels[env.longPaths]}</dd>
            <dt>WSL</dt><dd>{wslStatusLabels[env.wslStatus]}</dd>
          </dl>
        </div>
      )}
      <p className="muted">Sampled <SampleTime sampledAt={info.sampledAt} /></p>
    </section>
  );
}

export function LinuxPackages({ inventory }: { inventory: PackageInventory }) {
  const [search, setSearch] = useState('');
  const [source, setSource] = useState<PackageSource | ''>('');
  const [page, setPage] = useState(0);
  const isWindowsPackages = Boolean(inventory.windowsSources);
  const columns = useMemo(() => packageColumns(isWindowsPackages), [isWindowsPackages]);
  const sources = useMemo(() => {
    if (inventory.windowsSources) {
      return inventory.windowsSources.map(({ source, reading }): [PackageSource, PackageReading] => [source, reading]);
    }
    const readings: [PackageSource, PackageReading][] = [
      ['flatpakUser', inventory.flatpakUser],
      ['flatpakSystem', inventory.flatpakSystem],
    ];
    if (inventory.native) readings.unshift([inventory.native.source, inventory.native.reading]);
    return readings;
  }, [inventory]);
  const selectedSource = sources.some(([key]) => key === source) ? source : '';
  const activeSources = useMemo(
    () => selectedSource ? sources.filter(([key]) => key === selectedSource) : sources,
    [selectedSource, sources],
  );
  const rows = useMemo(() => {
    const needle = search.trim().toLowerCase();
    return activeSources.flatMap(([source, reading]) => {
      if (reading.status !== 'ready') return [];
      return reading.packages.filter((item) => [item.name, item.version, item.branch, item.architecture]
        .some((field) => field?.toLowerCase().includes(needle)))
        .map((item) => ({ ...item, source }));
    });
  }, [search, activeSources]);
  const pageCount = Math.ceil(rows.length / inventoryPageSize);
  const currentPage = Math.min(page, Math.max(0, pageCount - 1));
  const start = currentPage * inventoryPageSize;
  const readableSources = activeSources.filter(([, reading]) => reading.status === 'ready').length;
  const missingLinuxNative = !isWindowsPackages && !inventory.native && !selectedSource;

  return (
    <section className="linux-packages" aria-label="Installed packages">
      <FilterBar search={{ label: 'Search installed packages', placeholder: 'Search installed packages', value: search,
        onValueChange: (value) => { setSearch(value); setPage(0); } }} trailing={
        <select className="button secondary-button linux-inventory-source" aria-label="Package source" value={selectedSource}
          onChange={(event) => { setSource(event.currentTarget.value as PackageSource | ''); setPage(0); }}>
          <option value="">All sources</option>
          {sources.map(([source]) => <option key={source} value={source}>{sourceLabels[source]}</option>)}
        </select>
      } />
      <div className="linux-package-results" role="region" aria-label="Package results" tabIndex={0}>
        {missingLinuxNative && <CapabilityBanner title="Native package source unavailable"
          detail="DevOS could not identify a supported native package source." tone="warning" />}
        {activeSources.map(([source, reading]) => {
          return reading.status === 'unavailable' && <CapabilityBanner key={source} title={`${sourceLabels[source]} unavailable`}
            detail={issueLabels[reading.issue]} tone="warning" />;
        })}
        <div className="linux-inventory-status muted" role="status">
          {readableSources > 0 && <span>{rows.length} {search.trim() ? 'matching ' : ''}{rows.length === 1 ? 'package' : 'packages'}{readableSources < activeSources.length || missingLinuxNative ? ' from available sources' : ''}</span>}
          <span>Sampled <SampleTime sampledAt={inventory.sampledAt} /></span>
        </div>
        {rows.length > 0 ? (
          <>
            <InventoryPages label="Package pages" page={currentPage} pageCount={pageCount} onPageChange={setPage} />
            <DataTable label="Installed packages" columns={columns} rows={rows.slice(start, start + inventoryPageSize)}
              getRowId={(row) => JSON.stringify([row.source, row.name, row.architecture, row.version, row.branch])} />
          </>
        ) : readableSources > 0 && <EmptyState title={search.trim() ? 'No matching packages' : 'No installed packages from available sources'} />}
      </div>
    </section>
  );
}
