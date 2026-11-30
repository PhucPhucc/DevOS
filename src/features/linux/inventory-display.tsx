import type { LinuxInventoryIssue } from '../../ipc/linux';

export const issueLabels: Record<LinuxInventoryIssue, string> = {
  sourceMissing: 'Required local source is missing.',
  permissionDenied: 'Permission denied.',
  timedOut: 'The read timed out.',
  readFailed: 'The local source could not be read.',
  malformedData: 'The local source returned unreadable data.',
  limitReached: 'The local source exceeded the inventory limit.',
};

export const inventoryPageSize = 100;

export function SampleTime({ sampledAt }: { sampledAt: string }) {
  return <time dateTime={sampledAt}>{sampledAt.slice(0, 19).replace('T', ' ')} UTC</time>;
}

export function InventoryPages({ label, page, pageCount, onPageChange }: {
  label: string;
  page: number;
  pageCount: number;
  onPageChange: (page: number) => void;
}) {
  if (pageCount <= 1) return null;
  return <div className="linux-inventory-status" role="group" aria-label={label}>
    <button className="button secondary-button" type="button" disabled={page === 0}
      onClick={() => onPageChange(page - 1)}>Previous</button>
    <span>Page {page + 1} of {pageCount}</span>
    <button className="button secondary-button" type="button" disabled={page + 1 === pageCount}
      onClick={() => onPageChange(page + 1)}>Next</button>
  </div>;
}
