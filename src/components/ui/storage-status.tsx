import { AlertCircle, CircleCheck, CircleSlash, LoaderCircle, ShieldAlert } from 'lucide-react';
import type { StorageFeedback } from '../../features/settings/settings-storage';

const indicators = {
  available: CircleCheck,
  loading: LoaderCircle,
  denied: ShieldAlert,
  unavailable: CircleSlash,
  error: AlertCircle,
};

export function StorageStatus({ feedback, compact = false }: { feedback: StorageFeedback; compact?: boolean }) {
  const Icon = indicators[feedback.status];

  return (
    <div className="storage-status" data-status={feedback.status} data-compact={compact || undefined}
      role="status" title={compact ? feedback.detail : undefined}>
      <span className="status-title"><Icon size={compact ? 13 : 15} aria-hidden="true" />{compact && 'Storage: '}{feedback.title}</span>
      <p className={compact ? 'sr-only' : 'muted'}>{feedback.detail}</p>
    </div>
  );
}
