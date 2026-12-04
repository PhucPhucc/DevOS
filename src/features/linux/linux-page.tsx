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
import { getOsInfo, linuxOsQueryKey, listConfigBackups, listPackages, listUnits, userUnitAction, type ConfigBackup, type InstalledPackage, type OsInfo, type PackageInventory, type PackageReading, type PackageSource, type UnitInventory, type UnitScope, type UserUnitActionRequest, type UserUnitActionResult } from '../../ipc/linux';
import type { IpcError } from '../../ipc/settings';
import { InventoryPages, SampleTime, inventoryPageSize, issueLabels } from './inventory-display';
import { LinuxUnits } from './linux-units';
import { LinuxDotfiles } from './linux-dotfiles';

const sourceLabels = {
  rpm: 'RPM',
  dpkg: 'dpkg',
  pacman: 'pacman',
  flatpakUser: 'Flatpak (user)',
  flatpakSystem: 'Flatpak (system)',
} satisfies Record<PackageSource, string>;

type PackageRow = InstalledPackage & { source: PackageSource };

const columns: DataColumn<PackageRow>[] = [
  { id: 'name', label: 'Name', render: (row) => <span className="selectable">{row.name}</span> },
  { id: 'version', label: 'Version', render: (row) => row.version ?? 'Unknown' },
  { id: 'architecture', label: 'Architecture', render: (row) => row.architecture ?? 'Unknown' },
  { id: 'branch', label: 'Branch', render: (row) => row.branch ?? '—' },
  { id: 'source', label: 'Source', render: (row) => sourceLabels[row.source] },
];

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
    ...queryDefaults, queryKey: linuxOsQueryKey, queryFn: getOsInfo, enabled: visible && view === 'overview',
  });
  const packages = useQuery<PackageInventory, IpcError>({
    ...queryDefaults, queryKey: ['linux', 'packages'], queryFn: listPackages, enabled: visible && view === 'packages',
  });
  const userUnits = useUnitInventory('user', visible && view === 'units' && scope === 'user');
  const systemUnits = useUnitInventory('system', visible && view === 'units' && scope === 'system');
  const backups = useQuery<ConfigBackup[], IpcError>({
    ...queryDefaults, queryKey: ['linux', 'config-backups'], queryFn: listConfigBackups,
    enabled: visible && view === 'dotfiles',
  });
  const unitAction = useMutation<UserUnitActionResult, IpcError, UserUnitActionRequest>({
    mutationFn: userUnitAction,
    onSettled: () => userUnits.refetch({ cancelRefetch: false }),
  });
  const units = scope === 'user' ? userUnits : systemUnits;
  const active = { overview: os, packages, units, dotfiles: backups }[view];

  function selectView(next: keyof typeof loading) {
    if (next !== view && !unitAction.isPending) unitAction.reset();
    setView(next);
  }

  return (
    <>
      <ToolbarSlot title="Linux">
        <RefreshButton onRefresh={() => view === 'dotfiles'
          ? Promise.all([
            backups.refetch({ cancelRefetch: false }),
            dotfilesRefresh.current ? dotfilesRefresh.current() : Promise.resolve(),
          ])
          : active.refetch({ cancelRefetch: false })}
          aria-disabled={!visible || active.isFetching || (view === 'units' && scope === 'user' && unitAction.isPending) || (view === 'dotfiles' && dotfilesPending)} />
      </ToolbarSlot>
      <div className="linux-views" role="group" aria-label="Linux views">
        <button type="button" className="button secondary-button" aria-pressed={view === 'overview'}
          onClick={() => selectView('overview')}>Overview</button>
        <button type="button" className="button secondary-button" aria-pressed={view === 'packages'}
          onClick={() => selectView('packages')}>Packages</button>
        <button type="button" className="button secondary-button" aria-pressed={view === 'units'}
          onClick={() => selectView('units')}>Units</button>
        <button type="button" className="button secondary-button" aria-pressed={view === 'dotfiles'}
          onClick={() => selectView('dotfiles')}>Dotfiles</button>
      </div>
      {active.isError && (active.data ? (
        <CapabilityBanner title="Stale" tone="warning"
          detail={`${active.error.message} Showing the last available sample.`} />
      ) : <ErrorState message={active.error.message} />)}
      {active.isPending && <div className="linux-inventory-status" role="status">{loading[view]}</div>}
      {view === 'overview' && os.data && <LinuxOverview info={os.data} />}
      {view === 'packages' && packages.data && <LinuxPackages inventory={packages.data} />}
      {view === 'units' && <LinuxUnits scope={scope}
        onScopeChange={(next) => { if (!unitAction.isPending) unitAction.reset(); setScope(next); }}
        onClearActionNotice={() => { if (!unitAction.isPending) unitAction.reset(); }}
        inventory={units.data}
        actionsDisabled={!visible || units.isFetching || units.isError}
        actionPending={unitAction.isPending} actionRequest={unitAction.variables}
        actionResult={unitAction.data} actionError={unitAction.error?.message}
        onAction={(request) => unitAction.mutate(request)} />}
      {view === 'dotfiles' && <LinuxDotfiles visible={visible} backups={backups.data}
        refreshRef={dotfilesRefresh} onPendingChange={setDotfilesPending}
        onCreated={() => backups.refetch()} />}
    </>
  );
}

export function LinuxOverview({ info }: { info: OsInfo }) {
  const distribution = info.distribution;
  return (
    <section className="linux-overview" aria-label="Operating system information">
      <dl className="linux-os-fields">
        <dt>Distribution</dt><dd>{distribution.status === 'ready' ? distribution.name : 'Unknown'}</dd>
        <dt>Distribution ID</dt><dd>{distribution.status === 'ready' ? distribution.id ?? 'Unknown' : 'Unknown'}</dd>
        <dt>Distribution version</dt><dd>{distribution.status === 'ready' ? distribution.versionId ?? 'Unknown' : 'Unknown'}</dd>
        <dt>Kernel</dt><dd>{info.kernelRelease ?? 'Unknown'}</dd>
        <dt>Architecture</dt><dd>{info.architecture ?? 'Unknown'}</dd>
      </dl>
      {distribution.status === 'unavailable' && <CapabilityBanner title="Distribution unavailable"
        detail={issueLabels[distribution.issue]} tone="warning" />}
      <p className="muted">Sampled <SampleTime sampledAt={info.sampledAt} /></p>
    </section>
  );
}

export function LinuxPackages({ inventory }: { inventory: PackageInventory }) {
  const [search, setSearch] = useState('');
  const [source, setSource] = useState<PackageSource | ''>('');
  const [page, setPage] = useState(0);
  const sources = useMemo(() => {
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
        {!inventory.native && !selectedSource && <CapabilityBanner title="Native package source unavailable"
          detail="DevOS could not identify a supported native package source." tone="warning" />}
        {activeSources.map(([source, reading]) => {
          return reading.status === 'unavailable' && <CapabilityBanner key={source} title={`${sourceLabels[source]} unavailable`}
            detail={issueLabels[reading.issue]} tone="warning" />;
        })}
        <div className="linux-inventory-status muted" role="status">
          {readableSources > 0 && <span>{rows.length} {search.trim() ? 'matching ' : ''}{rows.length === 1 ? 'package' : 'packages'}{readableSources < activeSources.length || (!inventory.native && !selectedSource) ? ' from available sources' : ''}</span>}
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
