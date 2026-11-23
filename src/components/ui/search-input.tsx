import { useRef, type ComponentPropsWithoutRef } from 'react';
import { Search, X } from 'lucide-react';

export function SearchInput({ label, value, onValueChange, shortcut = true, ...inputProps }:
  Omit<ComponentPropsWithoutRef<'input'>, 'type' | 'value' | 'onChange'> & {
    label: string;
    value: string;
    onValueChange: (value: string) => void;
    shortcut?: boolean;
  }) {
  const input = useRef<HTMLInputElement>(null);

  return (
    <div className="search-input">
      <Search size={14} aria-hidden="true" />
      <input {...inputProps} ref={input} type="search" aria-label={label} value={value}
        data-view-search={shortcut || undefined} aria-keyshortcuts={shortcut ? '/' : undefined}
        onChange={(event) => onValueChange(event.currentTarget.value)} />
      {value && (
        <button type="button" className="search-clear" aria-label="Clear search"
          disabled={inputProps.disabled} onClick={() => { onValueChange(''); input.current?.focus(); }}>
          <X size={14} aria-hidden="true" />
        </button>
      )}
    </div>
  );
}
