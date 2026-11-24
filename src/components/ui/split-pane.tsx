import type { ReactElement, ReactNode } from 'react';
import { X } from 'lucide-react';

export function SplitPane({ children, inspector }: { children: ReactNode; inspector?: ReactElement | false | null }) {
  return (
    <div className="split-pane" data-inspector={Boolean(inspector) || undefined}>
      <div className="split-pane-primary">{children}</div>
      {inspector}
    </div>
  );
}

export function InspectorPane({ label, layout, onClose, children }: {
  label: string;
  layout?: 'scroll' | 'fill';
  onClose?: () => void;
  children: ReactNode;
}) {
  return (
    <aside className="inspector-pane" data-layout={layout} aria-label={label} tabIndex={0}>
      {onClose && (
        <button type="button" className="button icon-button inspector-close" onClick={onClose}
          aria-label={`Close ${label}`}>
          <X size={14} aria-hidden="true" />
        </button>
      )}
      {children}
    </aside>
  );
}
