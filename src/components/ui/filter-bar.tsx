import type { ComponentProps, ReactNode } from 'react';
import { SearchInput } from './search-input';

export function FilterBar({ search, status, trailing, className }: {
  search: ComponentProps<typeof SearchInput>;
  status?: ReactNode;
  trailing?: ReactNode;
  className?: string;
}) {
  return (
    <div className={className ? `filter-bar ${className}` : 'filter-bar'}>
      <div className="filter-bar-search">
        <SearchInput {...search} />
        {status}
      </div>
      {trailing ? <div className="filter-bar-trailing">{trailing}</div> : null}
    </div>
  );
}
