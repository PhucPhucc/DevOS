import { ArrowDown, ArrowUp, ArrowUpDown } from 'lucide-react';
import {
  memo,
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  type KeyboardEvent,
} from 'react';
import {
  DataTable,
  navigateTableRows,
  visibleTableRowButtons,
  type DataColumn,
} from '../../components/ui/data-table';
import { EmptyState } from '../../components/ui/empty-state';
import { FilterBar } from '../../components/ui/filter-bar';
import { StatusIndicator } from '../../components/ui/status-indicator';
import { normalizeIpcError } from '../../ipc/settings';
import {
  signalSystemProcess,
  type ProcessSignalAction,
  type SystemProcess,
} from '../../ipc/system';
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

export type ProcessActionNotice = {
  targetId: string;
  tone: 'neutral' | 'warning' | 'danger';
  message: string;
};

export type ProcessContextMenuState = {
  target: SelectedProcessTarget;
  xBucket: number;
  yBucket: number;
};

export function computeContextMenuBuckets(
  clientX: number,
  clientY: number,
  rect?: { left: number; top: number; width: number; height: number } | null,
): { xBucket: number; yBucket: number } {
  if (!rect || rect.width <= 0 || rect.height <= 0) {
    return { xBucket: 0, yBucket: 0 };
  }
  const rawX = Math.floor(((clientX - rect.left) / rect.width) * 8);
  const rawY = Math.floor(((clientY - rect.top) / rect.height) * 10);
  return {
    xBucket: Math.min(7, Math.max(0, Number.isFinite(rawX) ? rawX : 0)),
    yBucket: Math.min(9, Math.max(0, Number.isFinite(rawY) ? rawY : 0)),
  };
}

export async function executeProcessSignal(
  target: { id: string; pid: number; name: string },
  action: ProcessSignalAction,
  options?: {
    signalFn?: typeof signalSystemProcess;
    onRefresh?: () => Promise<void>;
  },
): Promise<ProcessActionNotice> {
  const signalFn = options?.signalFn ?? signalSystemProcess;
  try {
    const result = await signalFn(target.id, action);
    if (result.outcome === 'sent') {
      void Promise.resolve(options?.onRefresh?.()).catch(() => {});
      return {
        targetId: target.id,
        tone: 'neutral',
        message:
          result.message ??
          (action === 'kill'
            ? `Sent SIGKILL to ${target.name} (PID ${target.pid}).`
            : `Sent SIGTERM to ${target.name} (PID ${target.pid}).`),
      };
    }
    if (result.outcome === 'alreadyExited') {
      void Promise.resolve(options?.onRefresh?.()).catch(() => {});
      return {
        targetId: target.id,
        tone: 'warning',
        message: `${target.name} (PID ${target.pid}) had already exited.`,
      };
    }
    return {
      targetId: target.id,
      tone: 'neutral',
      message: 'Process action cancelled.',
    };
  } catch (err) {
    const normalized = normalizeIpcError(err, 'DevOS could not signal the selected process.');
    return {
      targetId: target.id,
      tone: 'danger',
      message: normalized.message,
    };
  }
}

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
  onRefresh?: () => Promise<void>;
  initialQuery?: string;
  initialSort?: ProcessSort;
  initialPage?: number;
  initialSelection?: SelectedProcessTarget | null;
  initialContextMenu?: ProcessContextMenuState | null;
  initialActionNotice?: ProcessActionNotice | null;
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
    prev.onRefresh === next.onRefresh &&
    prev.initialQuery === next.initialQuery &&
    prev.initialSort === next.initialSort &&
    prev.initialPage === next.initialPage &&
    prev.initialSelection === next.initialSelection &&
    prev.initialContextMenu === next.initialContextMenu &&
    prev.initialActionNotice === next.initialActionNotice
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
  onRefresh,
  initialQuery = '',
  initialSort = defaultProcessSort,
  initialPage = 0,
  initialSelection = null,
  initialContextMenu = null,
  initialActionNotice = null,
}: ProcessesPanelProps) {
  const [query, setQuery] = useState(initialQuery);
  const [sort, setSort] = useState<ProcessSort>(initialSort);
  const [page, setPage] = useState(initialPage);
  const [selectedTarget, setSelectedTarget] = useState<SelectedProcessTarget | null>(
    initialSelection ?? initialContextMenu?.target ?? null,
  );
  const [contextMenu, setContextMenu] = useState<ProcessContextMenuState | null>(initialContextMenu);
  const [actionNotice, setActionNotice] = useState<ProcessActionNotice | null>(initialActionNotice);
  const [pendingSignal, setPendingSignal] = useState<{
    targetId: string;
    action: ProcessSignalAction;
  } | null>(null);

  const panelRef = useRef<HTMLDivElement>(null);
  const selectedBarRef = useRef<HTMLElement>(null);
  const dismissButtonRef = useRef<HTMLButtonElement>(null);
  const resultsRef = useRef<HTMLDivElement>(null);
  const menuRef = useRef<HTMLDivElement>(null);
  const shouldFocusMenuRef = useRef(false);
  const hadBarFocusBeforeSignalRef = useRef(false);
  const mountedRef = useRef(true);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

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

  const visibleContextMenu =
    contextMenu && selection.status === 'active' && selection.process.id === contextMenu.target.id
      ? contextMenu
      : null;

  const restoreFocusToTable = useCallback(() => {
    const selectedButton = resultsRef.current?.querySelector<HTMLButtonElement>(
      'tr[data-selected="true"] [data-table-row-button]',
    );
    (selectedButton ?? resultsRef.current)?.focus();
  }, []);

  useEffect(() => {
    if (contextMenu && !visibleContextMenu) {
      setContextMenu(null);
    }
  }, [contextMenu, visibleContextMenu]);

  useEffect(() => {
    if (visibleContextMenu && shouldFocusMenuRef.current) {
      shouldFocusMenuRef.current = false;
      const menu = menuRef.current;
      const firstItem =
        menu?.querySelector<HTMLButtonElement>('[role="menuitem"]:not(:disabled)') ??
        menu?.querySelector<HTMLButtonElement>('[role="menuitem"]');
      firstItem?.focus();
    }
  }, [visibleContextMenu]);

  useEffect(() => {
    if (!visibleContextMenu) return;
    const handlePointerDown = (event: PointerEvent) => {
      if (event.target instanceof Node && menuRef.current?.contains(event.target)) return;
      setContextMenu(null);
    };
    const handleWindowBlur = () => {
      setContextMenu(null);
    };
    document.addEventListener('pointerdown', handlePointerDown);
    window.addEventListener('blur', handleWindowBlur);
    return () => {
      document.removeEventListener('pointerdown', handlePointerDown);
      window.removeEventListener('blur', handleWindowBlur);
    };
  }, [visibleContextMenu]);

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
                setContextMenu(null);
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

  const selectTarget = useCallback((target: SelectedProcessTarget) => {
    setSelectedTarget(target);
    setActionNotice((current) => (current?.targetId === target.id ? current : null));
  }, []);

  const clearSelection = useCallback(
    (restoreFocus = false) => {
      setSelectedTarget(null);
      setActionNotice(null);
      setContextMenu(null);
      if (restoreFocus) {
        restoreFocusToTable();
      }
    },
    [restoreFocusToTable],
  );

  const openContextMenuForRow = useCallback(
    (row: SystemProcess, clientX: number, clientY: number) => {
      const target = { id: row.id, pid: row.pid, name: row.name };
      const barShift = selectedTarget === null ? 42 : 0;
      const { xBucket, yBucket } = computeContextMenuBuckets(
        clientX,
        clientY + barShift,
        panelRef.current?.getBoundingClientRect(),
      );
      selectTarget(target);
      shouldFocusMenuRef.current = true;
      setContextMenu({ target, xBucket, yBucket });
    },
    [selectTarget, selectedTarget],
  );

  const handleSelectRow = (rowId: string) => {
    const match = allProcesses.find((process) => process.id === rowId);
    if (!match) return;
    setContextMenu(null);
    selectTarget({ id: match.id, pid: match.pid, name: match.name });
  };

  useEffect(() => {
    if (pendingSignal !== null || !hadBarFocusBeforeSignalRef.current) return;
    hadBarFocusBeforeSignalRef.current = false;
    const bar = selectedBarRef.current;
    if (bar) {
      const nextButton =
        bar.querySelector<HTMLButtonElement>('button:not(:disabled)') ?? dismissButtonRef.current;
      if (nextButton) {
        nextButton.focus();
        return;
      }
    }
    restoreFocusToTable();
  }, [pendingSignal, restoreFocusToTable]);

  const handleSignalTarget = useCallback(
    async (target: SelectedProcessTarget, action: ProcessSignalAction, fromMenu = false) => {
      if (pendingSignal !== null) return;
      setContextMenu(null);
      if (fromMenu) {
        restoreFocusToTable();
      } else if (
        document.activeElement instanceof Node &&
        selectedBarRef.current?.contains(document.activeElement)
      ) {
        hadBarFocusBeforeSignalRef.current = true;
      }
      setPendingSignal({ targetId: target.id, action });
      setActionNotice(null);
      const notice = await executeProcessSignal(target, action, { onRefresh });
      if (!mountedRef.current) return;
      setActionNotice(notice);
      setPendingSignal(null);
    },
    [pendingSignal, onRefresh, restoreFocusToTable],
  );

  const handleMenuKeyDown = useCallback(
    (event: KeyboardEvent<HTMLDivElement>) => {
      if (event.key === 'Escape') {
        event.preventDefault();
        event.stopPropagation();
        setContextMenu(null);
        restoreFocusToTable();
        return;
      }
      const items = [
        ...event.currentTarget.querySelectorAll<HTMLButtonElement>('[role="menuitem"]:not(:disabled)'),
      ];
      if (items.length === 0) return;
      const currentIndex =
        event.target instanceof HTMLButtonElement ? items.indexOf(event.target) : -1;
      if (event.key === 'ArrowDown') {
        event.preventDefault();
        const next = currentIndex < 0 ? 0 : (currentIndex + 1) % items.length;
        items[next]?.focus();
      } else if (event.key === 'ArrowUp') {
        event.preventDefault();
        const next = currentIndex < 0 ? items.length - 1 : (currentIndex - 1 + items.length) % items.length;
        items[next]?.focus();
      } else if (event.key === 'Home') {
        event.preventDefault();
        items[0]?.focus();
      } else if (event.key === 'End') {
        event.preventDefault();
        items[items.length - 1]?.focus();
      }
    },
    [restoreFocusToTable],
  );

  const jumpPage =
    selection.status === 'active' && selection.targetPage !== null && selection.targetPage !== safePage
      ? selection.targetPage
      : null;
  const visibleNotice =
    selectedTarget && actionNotice && actionNotice.targetId === selectedTarget.id
      ? actionNotice
      : null;

  return (
    <div
      ref={panelRef}
      className="processes-panel"
      onContextMenu={(event) => {
        if (event.target instanceof Element && event.target.closest('input, textarea, .selectable')) return;
        event.preventDefault();
      }}
      onKeyDown={(event) => {
        if (event.key === 'Escape') {
          if (visibleContextMenu) {
            event.preventDefault();
            setContextMenu(null);
            restoreFocusToTable();
            return;
          }
          if (selectedTarget && !(event.target instanceof HTMLInputElement)) {
            event.preventDefault();
            const barHadFocus = Boolean(
              event.target instanceof Node && selectedBarRef.current?.contains(event.target),
            );
            clearSelection(barHadFocus);
          }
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
            setContextMenu(null);
          },
        }}
        trailing={<StatusIndicator tone={badgeTone} label={badgeLabel} />}
      />

      {selectedTarget && selection.status !== 'none' && (
        <section
          ref={selectedBarRef}
          className="processes-selected-bar"
          aria-label="Selected process"
          data-exited={selection.status === 'exited' || undefined}
          data-stale={stale || undefined}
        >
          <p
            className="processes-selected-summary"
            role={selection.status === 'exited' ? 'status' : undefined}
          >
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
            {selection.status === 'active' && (
              <>
                <button
                  type="button"
                  className="button secondary-button process-bar-button"
                  disabled={pendingSignal !== null}
                  onClick={() => void handleSignalTarget(selectedTarget, 'terminate')}
                >
                  {pendingSignal?.targetId === selectedTarget.id && pendingSignal.action === 'terminate'
                    ? 'Ending…'
                    : 'End process'}
                </button>
                <button
                  type="button"
                  className="button secondary-button process-bar-button process-kill-button"
                  disabled={pendingSignal !== null}
                  onClick={() => void handleSignalTarget(selectedTarget, 'kill')}
                >
                  {pendingSignal?.targetId === selectedTarget.id && pendingSignal.action === 'kill'
                    ? 'Killing…'
                    : 'Force kill'}
                </button>
              </>
            )}
            {jumpPage !== null && (
              <button
                type="button"
                className="button secondary-button process-bar-button"
                onClick={() => {
                  setPage(jumpPage);
                  setContextMenu(null);
                }}
              >
                Show page {jumpPage + 1}
              </button>
            )}
            <button
              ref={selection.status === 'exited' ? dismissButtonRef : undefined}
              type="button"
              className="button secondary-button process-bar-button"
              onClick={() => clearSelection(true)}
            >
              {selection.status === 'exited' ? 'Dismiss' : 'Clear'}
            </button>
          </div>
          {visibleNotice && (
            <p
              role={visibleNotice.tone === 'danger' ? 'alert' : 'status'}
              className="processes-action-feedback selectable"
              data-tone={visibleNotice.tone}
            >
              {visibleNotice.message}
            </p>
          )}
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
              onClick={() => {
                setPage(safePage - 1);
                setContextMenu(null);
              }}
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
              onClick={() => {
                setPage(safePage + 1);
                setContextMenu(null);
              }}
            >
              Next
            </button>
          </nav>
        )}
      </div>

      <div
        ref={resultsRef}
        tabIndex={-1}
        className="processes-results"
        onScroll={() => {
          if (contextMenu) setContextMenu(null);
        }}
        onKeyDown={(event) => {
          if (
            (event.key === 'ContextMenu' || (event.key === 'F10' && event.shiftKey)) &&
            !event.altKey &&
            !event.ctrlKey &&
            !event.metaKey &&
            event.target instanceof HTMLButtonElement &&
            event.target.hasAttribute('data-table-row-button')
          ) {
            const rowButtons = visibleTableRowButtons(event.currentTarget);
            const rowIndex = rowButtons.indexOf(event.target);
            const row = rowIndex >= 0 ? pageRows[rowIndex] : undefined;
            if (row) {
              event.preventDefault();
              event.stopPropagation();
              const rowRect = (event.target.closest('tr') ?? event.target).getBoundingClientRect();
              const anchorX = rowRect.left + Math.min(rowRect.width * 0.25, 120);
              const anchorY = rowRect.top + rowRect.height / 2;
              openContextMenuForRow(row, anchorX, anchorY);
            }
            return;
          }
          navigateTableRows(event);
        }}
      >
        {!verified ? (
          !data.active ? (
            <EmptyState title="Process monitoring paused" detail={statusMessage ?? undefined} />
          ) : badgeLabel === 'Unavailable' ? (
            <EmptyState title="Process list unavailable" detail={statusMessage ?? undefined} />
          ) : (
            <EmptyState
              title="Sampling running processes"
              detail={statusMessage ?? 'Collecting baseline CPU usage.'}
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
                  setContextMenu(null);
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
            onRowContextMenu={(row, event) => {
              event.preventDefault();
              event.stopPropagation();
              openContextMenuForRow(row, event.clientX, event.clientY);
            }}
          />
        )}
      </div>

      {visibleContextMenu && (
        <div
          ref={menuRef}
          role="menu"
          aria-label={`Actions for ${visibleContextMenu.target.name} (PID ${visibleContextMenu.target.pid})`}
          className="process-context-menu"
          data-x={visibleContextMenu.xBucket}
          data-y={visibleContextMenu.yBucket}
          onBlur={(event) => {
            if (
              event.relatedTarget instanceof Node &&
              event.currentTarget.contains(event.relatedTarget)
            ) {
              return;
            }
            if (event.relatedTarget) {
              setContextMenu(null);
            }
          }}
          onKeyDown={handleMenuKeyDown}
        >
          <div className="process-context-header">
            <span className="process-context-title" title={visibleContextMenu.target.name}>
              {visibleContextMenu.target.name}
            </span>
            <span className="processes-mono muted tabular">PID {visibleContextMenu.target.pid}</span>
          </div>
          <button
            type="button"
            role="menuitem"
            className="process-context-item"
            disabled={pendingSignal !== null}
            onClick={() => void handleSignalTarget(visibleContextMenu.target, 'terminate', true)}
          >
            {pendingSignal?.targetId === visibleContextMenu.target.id &&
            pendingSignal.action === 'terminate'
              ? 'Ending…'
              : 'End process'}
          </button>
          <button
            type="button"
            role="menuitem"
            className="process-context-item"
            data-tone="danger"
            disabled={pendingSignal !== null}
            onClick={() => void handleSignalTarget(visibleContextMenu.target, 'kill', true)}
          >
            {pendingSignal?.targetId === visibleContextMenu.target.id && pendingSignal.action === 'kill'
              ? 'Killing…'
              : 'Force kill'}
          </button>
          <button
            type="button"
            role="menuitem"
            className="process-context-item"
            onClick={() => clearSelection(true)}
          >
            Clear
          </button>
        </div>
      )}
    </div>
  );
}

export const ProcessesPanel = memo(ProcessesPanelView, areProcessesPanelPropsEqual);
