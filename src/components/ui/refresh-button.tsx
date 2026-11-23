import { useEffect, useRef, useState } from 'react';
import { RefreshCw } from 'lucide-react';

const pulseDurationMs = 360;

export function RefreshButton({
  onRefresh, label = 'Refresh', title = label + ' (Ctrl+R)', className, disabled,
  'aria-label': accessibleLabel, 'aria-disabled': unavailable,
}: {
  onRefresh: () => void | Promise<unknown>;
  label?: string;
  title?: string;
  className?: string;
  disabled?: boolean;
  'aria-label'?: string;
  'aria-disabled'?: boolean;
}) {
  const [busy, setBusy] = useState(false);
  const [pulsing, setPulsing] = useState(false);
  const inFlight = useRef(false);
  const timer = useRef<ReturnType<typeof setTimeout>>(undefined);

  useEffect(() => () => clearTimeout(timer.current), []);

  async function handleRefresh() {
    if (disabled || unavailable || inFlight.current) return;
    inFlight.current = true;
    setBusy(true);
    setPulsing(true);
    clearTimeout(timer.current);
    timer.current = setTimeout(() => setPulsing(false), pulseDurationMs);

    try {
      await onRefresh();
    } finally {
      inFlight.current = false;
      setBusy(false);
    }
  }

  return (
    <button type="button" className={`button secondary-button refresh-button${className ? ' ' + className : ''}`}
      data-workbench-refresh data-refreshing={pulsing || busy ? 'true' : undefined}
      aria-keyshortcuts="Control+r" aria-label={accessibleLabel} title={title}
      aria-busy={busy || undefined} disabled={disabled} aria-disabled={unavailable || busy || undefined}
      onClick={handleRefresh}>
      <RefreshCw className="refresh-icon" size={15} aria-hidden="true" />
      <span>{label}</span>
    </button>
  );
}
