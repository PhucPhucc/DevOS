import type { ComponentProps, ReactNode } from 'react';
import { StatusIndicator } from './status-indicator';

export function CapabilityBanner({ title, detail, tone, children }: {
  title: string;
  detail?: string;
  tone?: ComponentProps<typeof StatusIndicator>['tone'];
  children?: ReactNode;
}) {
  return (
    <div className="capability-banner">
      <div role="status">
        <StatusIndicator tone={tone} label={title} />
        {detail && <p className="muted">{detail}</p>}
      </div>
      {children}
    </div>
  );
}
