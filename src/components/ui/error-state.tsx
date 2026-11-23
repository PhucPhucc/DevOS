import type { ReactNode } from 'react';

export function ErrorState({ message, children }: { message: string; children?: ReactNode }) {
  return <div className="error-state"><p role="alert">{message}</p>{children}</div>;
}
