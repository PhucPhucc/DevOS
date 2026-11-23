import type { ReactNode } from 'react';

export function EmptyState({ title, detail, children }: { title: string; detail?: string; children?: ReactNode }) {
  return (
    <div className="empty-state">
      <h2>{title}</h2>
      {detail && <p className="muted">{detail}</p>}
      {children}
    </div>
  );
}
