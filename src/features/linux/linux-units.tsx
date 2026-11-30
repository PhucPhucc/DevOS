import { useMemo, useRef, useState } from 'react';
import { CapabilityBanner } from '../../components/ui/capability-banner';
import { DataTable, navigateTableRows, visibleTableRowButtons, type DataColumn } from '../../components/ui/data-table';
import { EmptyState } from '../../components/ui/empty-state';
import { FilterBar } from '../../components/ui/filter-bar';
import { InspectorPane, SplitPane } from '../../components/ui/split-pane';
import type { SystemdUnit, UnitInventory, UnitScope, UserUnitAction, UserUnitActionRequest, UserUnitActionResult } from '../../ipc/linux';
import { InventoryPages, SampleTime, inventoryPageSize, issueLabels } from './inventory-display';

const actionLabels = { start: 'Start', stop: 'Stop', restart: 'Restart' } as const;

export function LinuxUnits({ scope, onScopeChange, onClearActionNotice, inventory, onAction, actionsDisabled, actionPending,
  actionRequest, actionResult, actionError }: {
  scope: UnitScope;
  onScopeChange: (scope: UnitScope) => void;
  onClearActionNotice?: () => void;
  inventory?: UnitInventory;
  onAction?: (request: UserUnitActionRequest) => void;
  actionsDisabled?: boolean;
  actionPending?: boolean;
  actionRequest?: UserUnitActionRequest;
  actionResult?: UserUnitActionResult;
  actionError?: string;
}) {
  const [search, setSearch] = useState('');
  const [page, setPage] = useState(0);
  const [selectedName, setSelectedName] = useState<string | null>(null);
  const list = useRef<HTMLDivElement>(null);
  const rows = useMemo(() => {
    const needle = search.trim().toLowerCase();
    return inventory?.units.filter(({ name, runtime }) => name.toLowerCase().includes(needle)
      || runtime?.description.toLowerCase().includes(needle)) ?? [];
  }, [inventory, search]);
  const pageCount = Math.ceil(rows.length / inventoryPageSize);
  const currentPage = Math.min(page, Math.max(0, pageCount - 1));
  const start = currentPage * inventoryPageSize;
  const visibleRows = rows.slice(start, start + inventoryPageSize);
  const selected = inventory?.units.find((unit) => unit.name === selectedName);

  function closeInspector() {
    const region = list.current;
    const row = region?.querySelector<HTMLButtonElement>('[data-table-row-button][aria-current="true"]');
    (row ?? (region && visibleTableRowButtons(region)[0]) ?? region)?.focus();
    setSelectedName(null);
  }

  return <section className="linux-units" aria-label="Systemd unit inventory" onKeyDown={(event) => {
    if (event.key === 'Escape' && selected && !event.defaultPrevented && !document.querySelector('dialog[open]')) {
      event.preventDefault();
      closeInspector();
    }
  }}>
    <FilterBar search={{ label: 'Search systemd units', placeholder: 'Search systemd units', value: search,
      onValueChange: (value) => { setSearch(value); setPage(0); } }} trailing={
      <select className="button secondary-button linux-inventory-source" aria-label="Unit scope" value={scope}
        onChange={(event) => { onScopeChange(event.currentTarget.value === 'user' ? 'user' : 'system'); setPage(0); setSelectedName(null); }}>
        <option value="user">User</option>
        <option value="system">System</option>
      </select>
    } />
    {inventory && <SplitPane inspector={selected && <InspectorPane label="Unit details" onClose={closeInspector}>
      <UnitDetails unit={selected} scope={scope} inventory={inventory} onAction={onAction}
        actionsDisabled={Boolean(actionsDisabled || actionPending)} />
    </InspectorPane>}>
    <div className="linux-unit-results" ref={list} role="region" aria-label="Unit results" tabIndex={0}
      onKeyDown={navigateTableRows}>
      {scope === 'user' && actionRequest && <UnitActionNotice request={actionRequest} pending={actionPending}
        result={actionResult} error={actionError} />}
      {inventory.runtimeIssue && <CapabilityBanner title="Runtime states unavailable"
        detail={issueLabels[inventory.runtimeIssue]} tone="warning" />}
      {inventory.unitFilesIssue && <CapabilityBanner title="Unit file states unavailable"
        detail={issueLabels[inventory.unitFilesIssue]} tone="warning" />}
      <div className="linux-inventory-status muted" role="status">
        <span>{rows.length} {search.trim() ? 'matching ' : ''}{rows.length === 1 ? 'unit' : 'units'}
          {(inventory.runtimeIssue || inventory.unitFilesIssue) ? ' from available data' : ''}</span>
        <span>Sampled <SampleTime sampledAt={inventory.sampledAt} /></span>
      </div>
      {rows.length ? <>
        <InventoryPages label="Unit pages" page={currentPage} pageCount={pageCount} onPageChange={setPage} />
        <UnitTable rows={visibleRows} inventory={inventory} selectedName={selectedName ?? ''}
          onSelect={(name) => { if (name !== selectedName) onClearActionNotice?.(); setSelectedName(name); }} />
      </> : <EmptyState title={search.trim() ? 'No matching units' : 'No units from available data'} />}
    </div></SplitPane>}
  </section>;
}

function UnitTable({ rows, inventory, selectedName, onSelect }: {
  rows: SystemdUnit[]; inventory: UnitInventory; selectedName: string; onSelect: (name: string) => void;
}) {
  const columns: DataColumn<SystemdUnit>[] = [
    { id: 'name', label: 'Unit', render: (row) => <>
      <span className="selectable">{row.name}</span>
      {row.runtime?.description && <div className="muted linux-unit-description">{row.runtime.description}</div>}
    </> },
    { id: 'load', label: 'Load', render: (row) => row.runtime?.loadState ?? (inventory.runtimeIssue ? 'Unknown' : 'Not loaded') },
    { id: 'active', label: 'Active', render: (row) => row.runtime?.activeState ?? (inventory.runtimeIssue ? 'Unknown' : '—') },
    { id: 'sub', label: 'Substate', render: (row) => row.runtime?.subState ?? (inventory.runtimeIssue ? 'Unknown' : '—') },
    { id: 'file', label: 'Unit file', render: (row) => row.unitFileState ?? (inventory.unitFilesIssue ? 'Unknown' : 'Not listed') },
  ];
  return <DataTable label="Systemd units" columns={columns} rows={rows} getRowId={(row) => row.name}
    selection={{ id: selectedName, onSelect }} />;
}

export function UnitDetails({ unit, scope, inventory, onAction, actionsDisabled }: {
  unit: SystemdUnit;
  scope: UnitScope;
  inventory: UnitInventory;
  onAction?: (request: UserUnitActionRequest) => void;
  actionsDisabled?: boolean;
}) {
  const actions = scope === 'user' && !inventory.runtimeIssue ? availableActions(unit) : [];
  return <div className="linux-unit-details">
    <h2 className="selectable">{unit.name}</h2>
    {unit.runtime?.description && <p className="muted">{unit.runtime.description}</p>}
    {actions.length > 0 && <div className="linux-unit-actions" role="group" aria-label="User service actions">
      {actions.map((action) => <button type="button" className="button secondary-button" key={action}
        disabled={actionsDisabled || !onAction} onClick={() => onAction?.({ unitName: unit.name, action })}>
        {actionLabels[action]}
      </button>)}
    </div>}
    <dl className="linux-os-fields">
      <dt>Scope</dt><dd>{scope === 'user' ? 'User' : 'System'}</dd>
      <dt>Active</dt><dd>{unit.runtime?.activeState ?? (inventory.runtimeIssue ? 'Unknown' : 'Not loaded')}</dd>
      <dt>Unit file</dt><dd>{unit.unitFileState ?? (inventory.unitFilesIssue ? 'Unknown' : 'Not listed')}</dd>
    </dl>
  </div>;
}

function availableActions(unit: SystemdUnit): UserUnitAction[] {
  if (!/^[A-Za-z0-9:_.@\\-]+\.service$/.test(unit.name) || unit.name.endsWith('@.service') ||
      (unit.unitFileState && ['masked', 'masked-runtime', 'alias'].includes(unit.unitFileState))) return [];
  if (unit.runtime && unit.runtime.loadState !== 'loaded') return [];
  if (unit.runtime?.activeState === 'active') return ['stop', 'restart'];
  if (!unit.runtime || ['inactive', 'failed'].includes(unit.runtime.activeState)) return ['start'];
  return [];
}

export function UnitActionNotice({ request, pending, result, error }: {
  request: UserUnitActionRequest; pending?: boolean; result?: UserUnitActionResult; error?: string;
}) {
  const title = `${actionLabels[request.action]} ${request.unitName}`;
  if (pending) return <CapabilityBanner title={title} detail="Action in progress…" />;
  if (error) return <CapabilityBanner title={title} detail={error} tone="danger" />;
  switch (result?.outcome) {
    case 'cancelled': return <CapabilityBanner title={title} detail="Cancelled." />;
    case 'completed': return <CapabilityBanner title={title} detail="systemd job completed." tone="success" />;
    case 'failed': return <CapabilityBanner title={title} detail={`systemd job failed (${result.reason}).`} tone="danger" />;
    case 'unconfirmed': return <CapabilityBanner title={title} tone="warning" detail={result.queued
      ? 'systemd queued the job. Its completion could not be verified.'
      : 'Could not verify whether systemd received the job.'} />;
    default: return null;
  }
}
