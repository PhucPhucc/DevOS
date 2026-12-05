import type { KeyboardEvent, MouseEvent, ReactNode } from 'react';

export type DataColumn<Row> = {
  id: string;
  label: string;
  header?: ReactNode;
  ariaSort?: 'ascending' | 'descending' | 'none';
  render: (row: Row) => ReactNode;
};

export function visibleTableRowButtons(region: HTMLElement) {
  return [...region.querySelectorAll<HTMLButtonElement>('[data-table-row-button]')]
    .filter((button) => !button.closest('details:not([open])'));
}

export function navigateTableRows(event: KeyboardEvent<HTMLElement>) {
  if (event.key !== 'ArrowDown' && event.key !== 'ArrowUp') return;
  if (!(event.target instanceof HTMLButtonElement) || !event.target.hasAttribute('data-table-row-button')) return;
  if (event.altKey || event.ctrlKey || event.metaKey || event.shiftKey || event.defaultPrevented) return;

  const buttons = visibleTableRowButtons(event.currentTarget);
  const index = buttons.indexOf(event.target);
  const next = buttons[index + (event.key === 'ArrowDown' ? 1 : -1)];
  event.preventDefault();
  next?.focus();
  next?.click();
}

export function DataTable<Row>({ label, columns, rows, getRowId, selection, onRowContextMenu }: {
  label: string;
  columns: readonly DataColumn<Row>[];
  rows: readonly Row[];
  getRowId: (row: Row) => string;
  selection?: { id: string; onSelect: (id: string) => void };
  onRowContextMenu?: (row: Row, event: MouseEvent<HTMLTableRowElement>) => void;
}) {
  const focusIndex = selection ? Math.max(0, rows.findIndex((row) => getRowId(row) === selection.id)) : -1;

  return (
    <table className="data-table" data-selectable={Boolean(selection) || undefined} aria-label={label}>
      <thead><tr>{columns.map(({ id, label: heading, header, ariaSort }) => <th key={id} scope="col" data-column={id} aria-sort={ariaSort}>{header ?? heading}</th>)}</tr></thead>
      <tbody>
        {rows.map((row, index) => {
          const rowId = getRowId(row);
          const selected = selection?.id === rowId;
          return (
            <tr key={rowId} data-selected={selected || undefined} onClick={selection && ((event) => {
              if (event.target instanceof Element && event.target.closest('button, a, input, select, textarea')) return;
              if (window.getSelection()?.isCollapsed === false) return;
              event.currentTarget.querySelector<HTMLButtonElement>('[data-table-row-button]')?.focus();
              selection.onSelect(rowId);
            })} onContextMenu={onRowContextMenu && ((event) => onRowContextMenu(row, event))}>
              {columns.map(({ id, render }, columnIndex) => (
                <td key={id} data-column={id}>
                  {selection && columnIndex === 0 ? (
                    <button className="data-table-select" type="button" data-table-row-button
                      tabIndex={index === focusIndex ? 0 : -1} aria-current={selected || undefined}
                      onClick={() => selection.onSelect(rowId)}>{render(row)}</button>
                  ) : render(row)}
                </td>
              ))}
            </tr>
          );
        })}
      </tbody>
    </table>
  );
}
