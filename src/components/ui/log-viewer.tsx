import { memo, useCallback, useEffect, useId, useRef, useState, type ReactNode, type UIEvent } from 'react';
import { ArrowDown, Copy, Eraser, RotateCcw } from 'lucide-react';
import { formatBytes } from '../../features/system/system-display';

export type LogStream = 'stdout' | 'stderr';

export type LogEntry = {
  sequence: number;
  timestamp: string;
  stream: LogStream;
  text: string;
  truncated: boolean;
  redacted: boolean;
};

export function safeLogText(value: string): string {
  return Array.from(value, (character) => {
    const code = character.codePointAt(0)!;
    if (code === 9) return character;
    const control = code < 32 || (code >= 127 && code <= 159);
    const bidi =
      code === 0x061c ||
      (code >= 0x200e && code <= 0x200f) ||
      (code >= 0x202a && code <= 0x202e) ||
      (code >= 0x2066 && code <= 0x206f);
    return control || bidi ? `\\u{${code.toString(16)}}` : character;
  }).join('');
}

export type LogStreamFilter = 'all' | LogStream;

export type LogViewerState =
  | { kind: 'noRuns' }
  | { kind: 'loading' }
  | { kind: 'empty'; activeRun: boolean }
  | { kind: 'unavailable'; message: string }
  | { kind: 'error'; message: string; onRetry?: () => void }
  | {
      kind: 'ready';
      entries: readonly LogEntry[];
      copyEntries: readonly LogEntry[];
      totalFilteredCount: number;
      totalRetainedCount: number;
      hiddenEarlierCount?: number;
      activeRun: boolean;
    };

export type LogViewerProps = {
  label: string;
  state: LogViewerState;
  streamFilter: LogStreamFilter;
  onStreamFilterChange: (next: LogStreamFilter) => void;
  follow: boolean;
  onFollowChange: (next: boolean) => void;
  canFollow: boolean;
  unreadBelowCount?: number;
  onJumpToLatest?: () => void;
  hasMoreBefore?: boolean;
  loadingEarlier?: boolean;
  canLoadMoreServer?: boolean;
  onShowEarlierCached?: () => void;
  onLoadEarlierServer?: () => void;
  earlierCachedStep?: number;
  clearedCount?: number;
  canClear?: boolean;
  onClearView?: () => void;
  onRestoreCleared?: () => void;
  droppedLines?: number;
  droppedBytes?: number;
  maxBytes?: number;
  truncatedLines?: number;
  redactedCount?: number;
  gapBeforeCursor?: boolean;
  staleError?: string;
  headerSlot?: ReactNode;
  noTargetText?: string;
  loadingText?: string;
  emptyActiveText?: string;
  emptyInactiveText?: string;
  earlierBufferText?: string;
  footerNote?: string;
  unitLabel?: string;
};

const streamOptions: readonly { value: LogStreamFilter; label: string }[] = [
  { value: 'all', label: 'All' },
  { value: 'stdout', label: 'stdout' },
  { value: 'stderr', label: 'stderr' },
];

function formatLogClock(timestamp: string): string {
  if (timestamp.length >= 19 && timestamp[10] === 'T') {
    return timestamp.slice(11, 19);
  }
  return timestamp;
}

export function resolveLogScrollContainer(viewport: HTMLElement | null): HTMLElement | null {
  if (!viewport) return null;
  const computedOverflowY =
    typeof window !== 'undefined' && typeof window.getComputedStyle === 'function'
      ? window.getComputedStyle(viewport).overflowY
      : '';
  if (computedOverflowY === 'visible') {
    return viewport.closest<HTMLElement>('.inspector-pane') ?? viewport;
  }
  if (
    computedOverflowY === 'auto' ||
    computedOverflowY === 'scroll' ||
    viewport.scrollHeight > viewport.clientHeight
  ) {
    return viewport;
  }
  const inspectorPane = viewport.closest<HTMLElement>('.inspector-pane');
  if (inspectorPane && inspectorPane.scrollHeight > inspectorPane.clientHeight) {
    return inspectorPane;
  }
  return viewport;
}

async function copyTextWithFallback(text: string, trigger: HTMLButtonElement): Promise<boolean> {
  try {
    if (typeof navigator !== 'undefined' && navigator.clipboard) {
      await navigator.clipboard.writeText(text);
      return true;
    }
  } catch {
    // Desktop WebKitGTK contexts may require the execCommand('copy') fallback.
  }
  if (typeof document === 'undefined') return false;
  const field = document.createElement('textarea');
  field.className = 'sr-only';
  field.value = text;
  field.readOnly = true;
  document.body.append(field);
  try {
    field.focus({ preventScroll: true });
    field.select();
    return document.execCommand('copy');
  } catch {
    return false;
  } finally {
    field.remove();
    trigger.focus({ preventScroll: true });
  }
}

const LogLineRow = memo(function LogLineRow({ entry }: { entry: LogEntry }) {
  return (
    <div
      className="log-line"
      data-stream={entry.stream}
      data-redacted={entry.redacted || undefined}
    >
      <span className="log-line-time muted tabular" title={entry.timestamp}>
        {formatLogClock(entry.timestamp)}
      </span>
      <span className="log-line-stream" data-stream={entry.stream}>
        {entry.stream === 'stderr' ? 'ERR' : 'OUT'}
      </span>
      <span className="log-line-text selectable">{safeLogText(entry.text)}</span>
      {entry.truncated && (
        <span className="log-line-tag" title="Line exceeded the 4 KiB per-line limit and was split">
          [line truncated]
        </span>
      )}
    </div>
  );
});

export function LogViewer({
  label,
  state,
  streamFilter,
  onStreamFilterChange,
  follow,
  onFollowChange,
  canFollow,
  unreadBelowCount = 0,
  onJumpToLatest,
  hasMoreBefore = false,
  loadingEarlier = false,
  canLoadMoreServer = false,
  onShowEarlierCached,
  onLoadEarlierServer,
  earlierCachedStep = 0,
  clearedCount = 0,
  canClear = false,
  onClearView,
  onRestoreCleared,
  droppedLines = 0,
  droppedBytes = 0,
  maxBytes = 1_048_576,
  truncatedLines = 0,
  redactedCount = 0,
  gapBeforeCursor = false,
  staleError,
  headerSlot,
  noTargetText = 'No runs recorded yet. Start this service to capture stdout and stderr.',
  loadingText = 'Loading run logs…',
  emptyActiveText = 'No log output yet. Waiting for stdout or stderr…',
  emptyInactiveText = 'This run exited without writing to stdout or stderr.',
  earlierBufferText = 'Earlier retained lines exist in the 1 MiB run buffer',
  footerNote = 'In-memory only (1 MiB/run) · Redaction is best-effort; avoid logging secrets.',
  unitLabel = 'per run',
}: LogViewerProps) {
  const filterGroupName = useId();
  const viewportRef = useRef<HTMLDivElement>(null);
  const autoScrollingRef = useRef(false);
  const scrollStateRef = useRef({ follow, canFollow, onFollowChange });
  scrollStateRef.current = { follow, canFollow, onFollowChange };
  const [copyStatus, setCopyStatus] = useState<string>();

  const tailSequence =
    state.kind === 'ready' && state.entries.length > 0
      ? state.entries[state.entries.length - 1].sequence
      : null;

  const scrollToLatest = useCallback((viewport: HTMLDivElement | null) => {
    const container = resolveLogScrollContainer(viewport);
    if (!container) return;
    autoScrollingRef.current = true;
    container.scrollTop = container.scrollHeight;
    autoScrollingRef.current = false;
  }, []);

  const evaluateScrollContainer = useCallback(
    (container: HTMLElement, viewport: HTMLDivElement) => {
      if (autoScrollingRef.current) return;
      if (resolveLogScrollContainer(viewport) !== container) return;
      const {
        follow: isFollowing,
        canFollow: allowFollow,
        onFollowChange: updateFollow,
      } = scrollStateRef.current;
      const atBottom = container.scrollHeight - container.scrollTop - container.clientHeight <= 16;
      if (!atBottom && isFollowing) {
        updateFollow(false);
      } else if (atBottom && !isFollowing && allowFollow) {
        updateFollow(true);
      }
    },
    [],
  );

  useEffect(() => {
    if (!follow || tailSequence === null) return;
    const viewport = viewportRef.current;
    if (!viewport) return;
    if (typeof window !== 'undefined') {
      const selection = window.getSelection?.();
      if (
        selection &&
        !selection.isCollapsed &&
        selection.rangeCount > 0 &&
        selection.getRangeAt(0).intersectsNode(viewport)
      ) {
        return;
      }
    }
    scrollToLatest(viewport);
  }, [follow, tailSequence, streamFilter, scrollToLatest]);

  useEffect(() => {
    const viewport = viewportRef.current;
    const inspectorPane = viewport?.closest<HTMLElement>('.inspector-pane');
    if (!viewport || !inspectorPane) return;
    const onInspectorScroll = () => {
      evaluateScrollContainer(inspectorPane, viewport);
    };
    inspectorPane.addEventListener('scroll', onInspectorScroll, { passive: true });
    return () => {
      inspectorPane.removeEventListener('scroll', onInspectorScroll);
    };
  }, [evaluateScrollContainer]);

  function handleScroll(event: UIEvent<HTMLDivElement>) {
    evaluateScrollContainer(event.currentTarget, event.currentTarget);
  }

  const copyableEntries = state.kind === 'ready' ? state.copyEntries : [];
  const hiddenCachedCount =
    state.kind === 'ready'
      ? (state.hiddenEarlierCount ?? Math.max(0, state.totalFilteredCount - state.entries.length))
      : 0;
  const cachedWindowTotal =
    state.kind === 'ready' ? state.entries.length + hiddenCachedCount : 0;

  async function handleCopy(trigger: HTMLButtonElement) {
    if (copyableEntries.length === 0) return;
    const payload = copyableEntries
      .map((entry) => `${entry.timestamp} [${entry.stream}] ${safeLogText(entry.text)}`)
      .join('\n');
    const ok = await copyTextWithFallback(payload, trigger);
    setCopyStatus(
      ok
        ? `Copied ${copyableEntries.length} ${copyableEntries.length === 1 ? 'line' : 'lines'}.`
        : 'Could not copy logs.',
    );
  }

  function handleJumpToLatest() {
    if (onJumpToLatest) {
      onJumpToLatest();
    } else {
      onFollowChange(true);
    }
    scrollToLatest(viewportRef.current);
  }

  const showWrapBanner = droppedLines > 0 || droppedBytes > 0 || gapBeforeCursor || truncatedLines > 0;

  return (
    <section className="log-viewer" aria-label={label}>
      {headerSlot && <div className="log-viewer-header">{headerSlot}</div>}

      <div className="log-viewer-toolbar">
        <div className="segmented-control log-stream-filter" role="radiogroup" aria-label="Filter log stream">
          {streamOptions.map((option) => (
            <label key={option.value}>
              <input
                className="sr-only"
                type="radio"
                name={filterGroupName}
                value={option.value}
                checked={streamFilter === option.value}
                onChange={() => onStreamFilterChange(option.value)}
              />
              <span>{option.label}</span>
            </label>
          ))}
        </div>

        <div className="log-viewer-actions">
          {canFollow && (
            <button
              type="button"
              className="button secondary-button log-toolbar-button"
              data-following={follow || undefined}
              aria-pressed={follow}
              onClick={() => {
                const next = !follow;
                onFollowChange(next);
                if (next) {
                  scrollToLatest(viewportRef.current);
                }
              }}
            >
              <ArrowDown size={13} aria-hidden="true" />
              <span>{follow ? 'Following' : 'Follow'}</span>
            </button>
          )}
          <button
            type="button"
            className="button secondary-button log-toolbar-button"
            disabled={copyableEntries.length === 0}
            onClick={(event) => {
              void handleCopy(event.currentTarget);
            }}
          >
            <Copy size={13} aria-hidden="true" />
            <span>Copy</span>
          </button>
          {onClearView && (
            <button
              type="button"
              className="button secondary-button log-toolbar-button"
              disabled={!canClear}
              onClick={onClearView}
            >
              <Eraser size={13} aria-hidden="true" />
              <span>Clear view</span>
            </button>
          )}
        </div>
      </div>

      {staleError && (
        <p className="log-viewer-banner log-viewer-banner-warning selectable" role="alert">
          Stale · {staleError}
        </p>
      )}

      {showWrapBanner && (
        <div className="log-viewer-banner log-viewer-banner-warning selectable tabular" role="status">
          {(droppedLines > 0 || droppedBytes > 0) && (
            <span>
              {droppedLines.toLocaleString()} earlier {droppedLines === 1 ? 'line' : 'lines'} (
              {formatBytes(droppedBytes)}) dropped — bounded to {formatBytes(maxBytes)} {unitLabel}.
            </span>
          )}
          {gapBeforeCursor && (
            <span>Output flood exceeded poll window; showing latest retained tail.</span>
          )}
          {truncatedLines > 0 && (
            <span>
              {truncatedLines.toLocaleString()} overlong {truncatedLines === 1 ? 'line' : 'lines'} truncated at 4 KiB.
            </span>
          )}
        </div>
      )}

      {clearedCount > 0 && onRestoreCleared && (
        <div className="log-viewer-banner tabular" role="status">
          <span>
            Cleared {clearedCount.toLocaleString()} earlier {clearedCount === 1 ? 'line' : 'lines'} from view.
          </span>
          <button
            type="button"
            className="button secondary-button log-toolbar-button"
            onClick={onRestoreCleared}
          >
            <RotateCcw size={12} aria-hidden="true" />
            <span>Show all retained</span>
          </button>
        </div>
      )}

      {!follow && unreadBelowCount > 0 && (
        <div className="log-viewer-banner tabular" role="status">
          <span>
            {unreadBelowCount.toLocaleString()} new {unreadBelowCount === 1 ? 'line' : 'lines'} below
          </span>
          <button
            type="button"
            className="button primary-button log-toolbar-button"
            onClick={handleJumpToLatest}
          >
            <ArrowDown size={12} aria-hidden="true" />
            <span>Jump to latest ({unreadBelowCount})</span>
          </button>
        </div>
      )}

      <div
        ref={viewportRef}
        className="log-viewer-viewport selectable"
        role="log"
        aria-live="off"
        aria-label={label}
        tabIndex={0}
        onScroll={handleScroll}
      >
        {state.kind === 'noRuns' && <p className="log-viewer-empty muted">{noTargetText}</p>}

        {state.kind === 'loading' && (
          <p className="log-viewer-empty muted" role="status">
            {loadingText}
          </p>
        )}

        {state.kind === 'unavailable' && (
          <p className="log-viewer-empty muted selectable" role="status">
            {state.message}
          </p>
        )}

        {state.kind === 'error' && (
          <div className="log-viewer-empty">
            <p className="service-form-error selectable" role="alert">
              {state.message}
            </p>
            {state.onRetry && (
              <button
                type="button"
                className="button secondary-button log-toolbar-button"
                onClick={state.onRetry}
              >
                Try again
              </button>
            )}
          </div>
        )}

        {state.kind === 'empty' && (
          <p className="log-viewer-empty muted" role="status">
            {state.activeRun ? emptyActiveText : emptyInactiveText}
          </p>
        )}

        {state.kind === 'ready' && (
          <>
            {hiddenCachedCount > 0 && onShowEarlierCached && (
              <div className="log-viewer-window-bar tabular">
                <span className="muted">
                  Showing latest {state.entries.length.toLocaleString()} of{' '}
                  {cachedWindowTotal.toLocaleString()} cached lines
                </span>
                <button
                  type="button"
                  className="button secondary-button log-toolbar-button"
                  onClick={onShowEarlierCached}
                >
                  Show {Math.min(earlierCachedStep || 300, hiddenCachedCount)} earlier
                </button>
              </div>
            )}

            {hiddenCachedCount === 0 && hasMoreBefore && canLoadMoreServer && onLoadEarlierServer && (
              <div className="log-viewer-window-bar tabular">
                <span className="muted">{earlierBufferText}</span>
                <button
                  type="button"
                  className="button secondary-button log-toolbar-button"
                  disabled={loadingEarlier}
                  onClick={onLoadEarlierServer}
                >
                  {loadingEarlier ? 'Loading earlier…' : 'Load earlier'}
                </button>
              </div>
            )}

            {state.entries.length === 0 ? (
              clearedCount > 0 && state.totalFilteredCount === 0 && streamFilter === 'all' ? (
                <p className="log-viewer-empty muted" role="status">
                  All {clearedCount.toLocaleString()} retained {clearedCount === 1 ? 'line' : 'lines'} hidden by Clear view.
                </p>
              ) : streamFilter !== 'all' ? (
                <div className="log-viewer-empty">
                  <p className="muted" role="status">
                    No {streamFilter} lines in the retained buffer.
                  </p>
                  <button
                    type="button"
                    className="button secondary-button log-toolbar-button"
                    onClick={() => onStreamFilterChange('all')}
                  >
                    Show all streams
                  </button>
                </div>
              ) : (
                <p className="log-viewer-empty muted" role="status">
                  {state.activeRun ? emptyActiveText : emptyInactiveText}
                </p>
              )
            ) : (
              <div className="log-viewer-lines">
                {state.entries.map((entry) => (
                  <LogLineRow key={entry.sequence} entry={entry} />
                ))}
              </div>
            )}
          </>
        )}
      </div>

      <footer className="log-viewer-footer muted tabular">
        <span>
          {footerNote}
          {redactedCount > 0 ? ` (${redactedCount.toLocaleString()} redacted)` : ''}
        </span>
        {copyStatus && (
          <span className="log-copy-status" role="status">
            {copyStatus}
          </span>
        )}
      </footer>
    </section>
  );
}
