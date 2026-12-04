import { ArrowDown, ArrowUp, ArrowUpDown } from 'lucide-react';
import { memo, useMemo, useState } from 'react';
import { DataTable, navigateTableRows, type DataColumn } from '../../components/ui/data-table';
import { EmptyState } from '../../components/ui/empty-state';
import { FilterBar } from '../../components/ui/filter-bar';
import { StatusIndicator } from '../../components/ui/status-indicator';
import type { SystemProcess } from '../../ipc/system';
import { formatBytes, formatSubsystemIssue, STALE_AFTER_MS } from './system-display';
import type { MonitorData } from './system-monitor';

type ProcessBadgeLabel = 'Live' | 'Sampling' | 'Stale' | 'Partial' | 'Paused' | 'Unavailable';
type ProcessBadgeTone = 'success' | 'warning' | 'danger' | 'neutral';

export const PROCESS_PAGE_SIZE = 100;

export type ProcessSortField = 'cpu' | 'memory' | 'name' | 'pid';
export type SortDirection = 'asc' | 'desc';
export type ProcessSort = {
  field: ProcessSortField;
  direction: SortDirection;
};

export const defaultProcessSort: ProcessSort = {
  field: 'cpu',
  direction: 'desc',
};

export type SelectedProcessTarget = {
  id: string;
  pid: number;
  name: string;
};

export type ResolvedProcessSelection =
  | {
      status: 'none';
      process: null;
      tableSelectedId: '';
      targetPage: null;
      filteredOut: false;
      reusedPidProcess: null;
    }
  | {
      status: 'pending';
      process: null;
      tableSelectedId: '';
      targetPage: null;
      filteredOut: false;
      reusedPidProcess: null;
    }
  | {
      status: 'active';
      process: SystemProcess;
      tableSelectedId: string;
      targetPage: number | null;
      filteredOut: boolean;
      reusedPidProcess: null;
    }
  | {
      status: 'exited';
      process: null;
      tableSelectedId: '';
      targetPage: null;
      filteredOut: false;
      reusedPidProcess: SystemProcess | null;
    };

function defaultDirectionFor(field: ProcessSortField): SortDirection {
  return field === 'cpu' || field === 'memory' ? 'desc' : 'asc';
}

export function nextProcessSort(current: ProcessSort, field: ProcessSortField): ProcessSort {
  if (current.field === field) {
    return {
      field,
      direction: current.direction === 'asc' ? 'desc' : 'asc',
    };
  }
  return {
    field,
    direction: defaultDirectionFor(field),
  };
}

export function filterProcesses(processes: readonly SystemProcess[], query: string): SystemProcess[] {
  const normalized = query.trim().toLowerCase();
  if (!normalized) return processes.slice();
  return processes.filter(
    (process) =>
      process.name.toLowerCase().includes(normalized) || String(process.pid).includes(normalized),
  );
}

function cpuAvailabilityRank(process: SystemProcess): number {
  if (process.cpuStatus === 'ready' && process.cpuPercent !== null) return 0;
  if (process.cpuStatus === 'initializing') return 1;
  return 2;
}

const processNameBaseCollator = new Intl.Collator(undefined, { sensitivity: 'base' });
const processNameExactCollator = new Intl.Collator();

function compareProcessNames(a: SystemProcess, b: SystemProcess): number {
  const insensitive = processNameBaseCollator.compare(a.name, b.name);
  if (insensitive !== 0) return insensitive;
  return processNameExactCollator.compare(a.name, b.name);
}

function compareTieBreak(a: SystemProcess, b: SystemProcess): number {
  if (a.pid !== b.pid) return a.pid - b.pid;
  return processNameExactCollator.compare(a.id, b.id);
}

export function sortProcesses(processes: readonly SystemProcess[], sort: ProcessSort): SystemProcess[] {
  const sign = sort.direction === 'asc' ? 1 : -1;
  return processes.slice().sort((a, b) => {
    let primary = 0;
    switch (sort.field) {
      case 'cpu': {
        const rankDiff = cpuAvailabilityRank(a) - cpuAvailabilityRank(b);
        if (rankDiff !== 0) return rankDiff;
        if (a.cpuPercent !== null && b.cpuPercent !== null && a.cpuPercent !== b.cpuPercent) {
          primary = (a.cpuPercent - b.cpuPercent) * sign;
        }
        break;
      }
      case 'memory': {
        if (a.memoryBytes !== b.memoryBytes) {
          primary = (a.memoryBytes - b.memoryBytes) * sign;
        }
        break;
      }
      case 'name': {
        primary = compareProcessNames(a, b) * sign;
        break;
      }
      case 'pid': {
        primary = (a.pid - b.pid) * sign;
        break;
      }
    }
    return primary !== 0 ? primary : compareTieBreak(a, b);
  });
}

export function processesSampleIsStale(data: MonitorData): boolean {
  const verified = data.processes.verified;
  if (!verified) return false;
  const latest = data.processes.snapshot;
  const aged = data.now - Date.parse(verified.sampledAt) > STALE_AFTER_MS;
  return Boolean(
    !data.active ||
      data.processes.awaitingFresh ||
      data.processes.failure ||
      data.failure ||
      latest?.status !== 'ready' ||
      aged,
  );
}

export function resolveProcessSelection(
  target: SelectedProcessTarget | null,
  allProcesses: readonly SystemProcess[],
  hasSnapshot: boolean,
  visibleRows: readonly SystemProcess[],
  pageIndex: number,
  pageSize = PROCESS_PAGE_SIZE,
): ResolvedProcessSelection {
  if (!target) {
    return {
      status: 'none',
      process: null,
      tableSelectedId: '',
      targetPage: null,
      filteredOut: false,
      reusedPidProcess: null,
    };
  }
  if (!hasSnapshot) {
    return {
      status: 'pending',
      process: null,
      tableSelectedId: '',
      targetPage: null,
      filteredOut: false,
      reusedPidProcess: null,
    };
  }
  const exact = allProcesses.find((process) => process.id === target.id) ?? null;
  if (!exact) {
    const reusedPidProcess =
      allProcesses.find((process) => process.pid === target.pid && process.id !== target.id) ?? null;
    return {
      status: 'exited',
      process: null,
      tableSelectedId: '',
      targetPage: null,
      filteredOut: false,
      reusedPidProcess,
    };
  }
  const visibleIndex = visibleRows.findIndex((process) => process.id === exact.id);
  if (visibleIndex < 0) {
    return {
      status: 'active',
      process: exact,
      tableSelectedId: '',
      targetPage: null,
      filteredOut: true,
      reusedPidProcess: null,
    };
  }
  const targetPage = Math.floor(visibleIndex / Math.max(1, pageSize));
  return {
    status: 'active',
    process: exact,
    tableSelectedId: targetPage === pageIndex ? exact.id : '',
    targetPage,
    filteredOut: false,
    reusedPidProcess: null,
  };
}

function formatProcessCpu(process: SystemProcess): string {
  if (process.cpuStatus === 'ready' && process.cpuPercent !== null) {
    return `${process.cpuPercent.toFixed(1)}%`;
  }
  if (process.cpuStatus === 'initializing') {
    return 'Sampling';
  }
  return 'Unknown';
}

function formatProcessCount(filtered: number, total: number, isFiltered: boolean): string {
  const unit = total === 1 ? 'process' : 'processes';
  if (isFiltered && filtered !== total) {
    return `${filtered} of ${total} ${unit}`;
  }
  return `${filtered} ${filtered === 1 ? 'process' : 'processes'}`;
}

function resolveProcessBanner(data: MonitorData): {
  stale: boolean;
  badgeLabel: ProcessBadgeLabel;
  badgeTone: ProcessBadgeTone;
  statusMessage: string | null;
  sampledAt: string | undefined;
} {
  const procState = data.processes;
  const verified = procState.verified;
  const latest = procState.snapshot;
  const failureMessage = procState.failure ?? data.failure?.message ?? null;
  const stale = processesSampleIsStale(data);
  const sampledAt = verified?.sampledAt ?? latest?.sampledAt;

  const partialReason = (() => {
    if (stale || latest?.status !== 'ready') return null;
    const issueText = latest.issue ? formatSubsystemIssue('processes', latest.issue.code, true) : null;
    if (issueText && latest.truncated) {
      return `${issueText} Process list reached the read cap.`;
    }
    if (issueText) return issueText;
    if (latest.truncated) {
      return 'Process list reached the read cap; some processes may be omitted.';
    }
    return null;
  })();

  let statusMessage: string | null = null;
  if (!data.active) {
    statusMessage = 'Paused';
  } else if (failureMessage) {
    statusMessage = failureMessage;
  } else if (partialReason) {
    statusMessage = partialReason;
  } else if (latest?.issue) {
    statusMessage = formatSubsystemIssue('processes', latest.issue.code);
  } else if (procState.awaitingFresh || !latest || stale) {
    statusMessage = 'Waiting for a fresh sample';
  }

  let badgeLabel: ProcessBadgeLabel = 'Live';
  let badgeTone: ProcessBadgeTone = 'success';

  if (stale) {
    badgeLabel = 'Stale';
    badgeTone = 'warning';
  } else if (!data.active && !verified) {
    badgeLabel = 'Paused';
    badgeTone = 'neutral';
  } else if (partialReason) {
    badgeLabel = 'Partial';
    badgeTone = 'warning';
  } else if (!verified) {
    if (failureMessage) {
      badgeLabel = 'Unavailable';
      badgeTone = 'danger';
    } else if (latest?.status === 'unavailable') {
      badgeLabel = 'Unavailable';
      badgeTone =
        latest.issue?.code === 'SOURCE_MISSING' || latest.issue?.code === 'COUNTERS_RESET'
          ? 'neutral'
          : 'warning';
    } else {
      badgeLabel = 'Sampling';
      badgeTone = 'neutral';
    }
  }

  return { stale, badgeLabel, badgeTone, statusMessage, sampledAt };
}

export type ProcessesPanelProps = {
  data: MonitorData;
  initialQuery?: string;
  initialSort?: ProcessSort;
  initialPage?: number;
  initialSelection?: SelectedProcessTarget | null;
};

export function areProcessesPanelPropsEqual(
  prev: ProcessesPanelProps,
  next: ProcessesPanelProps,
): boolean {
  return (
    prev.data.active === next.data.active &&
    prev.data.failure === next.data.failure &&
    prev.data.processes === next.data.processes &&
    processesSampleIsStale(prev.data) === processesSampleIsStale(next.data) &&
    prev.initialQuery === next.initialQuery &&
    prev.initialSort === next.initialSort &&
    prev.initialPage === next.initialPage &&
    prev.initialSelection === next.initialSelection
  );
}

const columnDefinitions: readonly {
  id: ProcessSortField;
  label: string;
}[] = [
  { id: 'name', label: 'Process' },
  { id: 'pid', label: 'PID' },
  { id: 'cpu', label: 'CPU' },
  { id: 'memory', label: 'Memory' },
];

function ProcessesPanelView({
  data,
  initialQuery = '',
  initialSort = defaultProcessSort,
  initialPage = 0,
  initialSelection = null,
}: ProcessesPanelProps) {
  const [query, setQuery] = useState(initialQuery);
  const [sort, setSort] = useState<ProcessSort>(initialSort);
  const [page, setPage] = useState(initialPage);
  const [selectedTarget, setSelectedTarget] = useState<SelectedProcessTarget | null>(initialSelection);

  const verified = data.processes.verified;
  const allProcesses = useMemo(() => verified?.processes ?? [], [verified]);

  const filteredProcesses = useMemo(
    () => filterProcesses(allProcesses, query),
    [allProcesses, query],
  );
  const sortedProcesses = useMemo(
    () => sortProcesses(filteredProcesses, sort),
    [filteredProcesses, sort],
  );

  const pageCount = Math.max(1, Math.ceil(sortedProcesses.length / PROCESS_PAGE_SIZE));
  const safePage = Math.min(page, pageCount - 1);
  const pageRows = useMemo(
    () => sortedProcesses.slice(safePage * PROCESS_PAGE_SIZE, (safePage + 1) * PROCESS_PAGE_SIZE),
    [sortedProcesses, safePage],
  );

  const selection = useMemo(
    () =>
      resolveProcessSelection(
        selectedTarget,
        allProcesses,
        Boolean(verified),
        sortedProcesses,
        safePage,
        PROCESS_PAGE_SIZE,
      ),
    [selectedTarget, allProcesses, verified, sortedProcesses, safePage],
  );

  const { stale, badgeLabel, badgeTone, statusMessage, sampledAt } = resolveProcessBanner(data);
  const hasFilter = query.trim().length > 0;

  const columns = useMemo<DataColumn<SystemProcess>[]>(
    () =>
      columnDefinitions.map(({ id, label }) => {
        const active = sort.field === id;
        const ariaSort = active ? (sort.direction === 'asc' ? 'ascending' : 'descending') : 'none';
        return {
          id,
          label,
          ariaSort,
          header: (
            <button
              type="button"
              className="process-sort-button"
              data-active={active || undefined}
              onClick={() => {
                setSort((current) => nextProcessSort(current, id));
                setPage(0);
              }}
            >
              <span>{label}</span>
              {active ? (
                sort.direction === 'asc' ? (
                  <ArrowUp size={12} aria-hidden="true" />
                ) : (
                  <ArrowDown size={12} aria-hidden="true" />
                )
              ) : (
                <ArrowUpDown size={12} aria-hidden="true" />
              )}
            </button>
          ),
          render: (row) => {
            switch (id) {
              case 'name':
                return (
                  <span className="process-name-text" title={row.name}>
                    {row.name}
                  </span>
                );
              case 'pid':
                return <span className="processes-mono tabular">{row.pid}</span>;
              case 'cpu': {
                const text = formatProcessCpu(row);
                const ready = row.cpuStatus === 'ready' && row.cpuPercent !== null;
                return (
                  <span
                    className={ready ? 'processes-mono tabular' : 'processes-mono muted'}
                    title={
                      !ready && row.cpuIssue
                        ? formatSubsystemIssue('processes', row.cpuIssue)
                        : undefined
                    }
                  >
                    {text}
                  </span>
                );
              }
              case 'memory':
                return <span className="processes-mono tabular">{formatBytes(row.memoryBytes)}</span>;
            }
          },
        };
      }),
    [sort],
  );

  const handleSelectRow = (rowId: string) => {
    const match = allProcesses.find((process) => process.id === rowId);
    if (!match) return;
    setSelectedTarget({ id: match.id, pid: match.pid, name: match.name });
  };
  const jumpPage =
    selection.status === 'active' && selection.targetPage !== null && selection.targetPage !== safePage
      ? selection.targetPage
      : null;

  return (
    <div
      className="processes-panel"
      onKeyDown={(event) => {
        if (event.key === 'Escape' && selectedTarget && !(event.target instanceof HTMLInputElement)) {
          event.preventDefault();
          setSelectedTarget(null);
        }
      }}
    >
      <FilterBar
        search={{
          label: 'Filter processes by name or PID',
          placeholder: 'Search processes or PID...',
          value: query,
          onValueChange: (next) => {
            setQuery(next);
            setPage(0);
          },
        }}
        trailing={<StatusIndicator tone={badgeTone} label={badgeLabel} />}
      />

      {selectedTarget && selection.status !== 'none' && (
        <section
          className="processes-selected-bar"
          aria-label="Selected process"
          data-exited={selection.status === 'exited' || undefined}
          data-stale={stale || undefined}
        >
          <p className="processes-selected-summary" role="status">
            {selection.status === 'exited' ? (
              <>
                <span className="processes-selected-badge">Exited</span>{' '}
                <span>
                  Process {selectedTarget.name} (PID {selectedTarget.pid}) exited.
                </span>
                {selection.reusedPidProcess && (
                  <span className="muted">
                    {' '}
                    PID {selectedTarget.pid} is now assigned to {selection.reusedPidProcess.name}.
                  </span>
                )}
              </>
            ) : selection.status === 'active' ? (
              <>
                <span className="processes-selected-badge">
                  {stale ? 'Stale' : 'Selected'}
                </span>{' '}
                <strong>{selection.process.name}</strong>{' '}
                <span className="processes-mono tabular muted">
                  PID {selection.process.pid} · CPU {formatProcessCpu(selection.process)} · RAM{' '}
                  {formatBytes(selection.process.memoryBytes)}
                </span>
                {selection.filteredOut && <span className="muted"> · Hidden by search</span>}
              </>
            ) : (
              <>
                <span className="processes-selected-badge">Selected</span>{' '}
                <strong>{selectedTarget.name}</strong>{' '}
                <span className="processes-mono tabular muted">
                  PID {selectedTarget.pid} · Waiting for sample
                </span>
              </>
            )}
          </p>
          <div className="processes-selected-actions">
            {jumpPage !== null && (
              <button
                type="button"
                className="button secondary-button process-bar-button"
                onClick={() => setPage(jumpPage)}
              >
                Show page {jumpPage + 1}
              </button>
            )}
            <button
              type="button"
              className="button secondary-button process-bar-button"
              onClick={() => setSelectedTarget(null)}
            >
              {selection.status === 'exited' ? 'Dismiss' : 'Clear'}
            </button>
          </div>
        </section>
      )}

      <div className="processes-status">
        <div className="processes-status-summary">
          {verified && (
            <span className="tabular muted">
              {formatProcessCount(sortedProcesses.length, allProcesses.length, hasFilter)}
            </span>
          )}
          {sampledAt && (
            <time className="system-sample-time muted tabular" dateTime={sampledAt} title={sampledAt}>
              {stale ? 'Last sample' : 'Sampled'} {sampledAt.slice(11, 19)} UTC
            </time>
          )}
          {statusMessage && (
            <p role="status" className="processes-status-note">
              {statusMessage}
            </p>
          )}
        </div>

        {pageCount > 1 && (
          <nav className="processes-pages" aria-label="Process pages">
            <button
              type="button"
              className="button secondary-button process-bar-button"
              disabled={safePage === 0}
              onClick={() => setPage(safePage - 1)}
            >
              Previous
            </button>
            <span className="muted tabular">
              Page {safePage + 1} of {pageCount}
            </span>
            <button
              type="button"
              className="button secondary-button process-bar-button"
              disabled={safePage + 1 >= pageCount}
              onClick={() => setPage(safePage + 1)}
            >
              Next
            </button>
          </nav>
        )}
      </div>

      <div className="processes-results" onKeyDown={navigateTableRows}>
        {!verified ? (
          !data.active ? (
            <EmptyState title="Process monitoring paused" detail={statusMessage ?? undefined} />
          ) : badgeLabel === 'Unavailable' ? (
            <EmptyState title="Process list unavailable" detail={statusMessage ?? undefined} />
          ) : (
            <EmptyState
              title="Sampling running processes"
              detail={statusMessage ?? 'Collecting baseline CPU usage from /proc.'}
            />
          )
        ) : allProcesses.length === 0 ? (
          <EmptyState title="No processes reported" detail={statusMessage ?? undefined} />
        ) : sortedProcesses.length === 0 ? (
          <EmptyState title="No matching processes" detail="Try another process name or PID.">
            {hasFilter && (
              <button
                type="button"
                className="button secondary-button"
                onClick={() => {
                  setQuery('');
                  setPage(0);
                }}
              >
                Clear search
              </button>
            )}
          </EmptyState>
        ) : (
          <DataTable
            label="Processes"
            columns={columns}
            rows={pageRows}
            getRowId={(row) => row.id}
            selection={{
              id: selection.tableSelectedId,
              onSelect: handleSelectRow,
            }}
          />
        )}
      </div>
    </div>
  );
}

export const ProcessesPanel = memo(ProcessesPanelView, areProcessesPanelPropsEqual);
