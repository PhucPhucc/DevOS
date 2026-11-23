export function StatusIndicator({ tone = 'neutral', label }: {
  tone?: 'neutral' | 'success' | 'warning' | 'danger';
  label: string;
}) {
  return <span className="status-indicator" data-tone={tone}><span aria-hidden="true" />{label}</span>;
}
