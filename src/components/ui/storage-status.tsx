import { AlertCircle, CircleCheck, CircleSlash, LoaderCircle, ShieldAlert } from 'lucide-react';
import type { StorageFeedback } from '../../features/settings/settings-storage';

const indicators = {
  available: CircleCheck,
  loading: LoaderCircle,
  denied: ShieldAlert,
  unavailable: CircleSlash,
  error: AlertCircle,
};

export function StorageStatus({ feedback }: { feedback: StorageFeedback }) {
  const Icon = indicators[feedback.status];

  return (
    <div className="storage-status" data-status={feedback.status} role="status">
      <span className="status-title"><Icon size={15} aria-hidden="true" />{feedback.title}</span>
      <p className="muted">{feedback.detail}</p>
    </div>
  );
}
