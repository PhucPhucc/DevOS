import { useCallback, useEffect, useRef, useState, type KeyboardEvent } from 'react';
import { useNavigate } from '@tanstack/react-router';
import { ArrowUpRight, Search, X } from 'lucide-react';
import { routes, type AppRoute } from './navigation';

export function CommandPalette() {
  const navigate = useNavigate();
  const dialog = useRef<HTMLDialogElement>(null);
  const input = useRef<HTMLInputElement>(null);
  const opener = useRef<HTMLElement | null>(null);
  const [search, setSearch] = useState('');
  const [index, setIndex] = useState(0);
  const results = routes.filter(({ label }) => label.toLowerCase().includes(search.trim().toLowerCase()));
  const active = results[index];

  const open = useCallback(() => {
    if (!dialog.current || dialog.current.open) return;
    opener.current = document.activeElement instanceof HTMLElement ? document.activeElement : null;
    setSearch('');
    setIndex(0);
    dialog.current.showModal();
    input.current?.focus();
  }, []);

  useEffect(() => {
    function onShortcut(event: globalThis.KeyboardEvent) {
      if (event.ctrlKey && !event.altKey && !event.shiftKey && !event.metaKey && event.key.toLowerCase() === 'k') {
        event.preventDefault();
        open();
      }
    }
    window.addEventListener('keydown', onShortcut);
    return () => window.removeEventListener('keydown', onShortcut);
  }, [open]);

  function close() {
    dialog.current?.close();
  }

  function choose(to: AppRoute) {
    close();
    void navigate({ to });
  }

  function onSearchKey(event: KeyboardEvent<HTMLInputElement>) {
    if (event.nativeEvent.isComposing || results.length === 0) return;
    if (event.key === 'ArrowDown' || event.key === 'ArrowUp') {
      event.preventDefault();
      const direction = event.key === 'ArrowDown' ? 1 : -1;
      setIndex((current) => (current + direction + results.length) % results.length);
    } else if (event.key === 'Enter' && active) {
      event.preventDefault();
      choose(active.to);
    }
  }

  return (
    <>
      <button type="button" className="button command-trigger" aria-haspopup="dialog" aria-keyshortcuts="Control+k" onClick={open}>
        <Search size={16} aria-hidden="true" />
        <span>Search commands</span>
        <span className="shortcut" aria-hidden="true"><kbd>Ctrl</kbd><kbd>K</kbd></span>
      </button>
      <dialog ref={dialog} className="command-palette" aria-labelledby="command-title" onClose={() => {
        if (document.activeElement === document.body) opener.current?.focus();
      }}>
        <h2 id="command-title" className="sr-only">Command palette</h2>
        <div className="command-search">
          <Search size={19} aria-hidden="true" />
          <input
            ref={input}
            type="text"
            role="combobox"
            aria-label="Find a command"
            aria-controls="command-results"
            aria-expanded="true"
            aria-autocomplete="list"
            aria-activedescendant={active ? `command-${index}` : undefined}
            placeholder="Go to…"
            value={search}
            onChange={(event) => { setSearch(event.target.value); setIndex(0); }}
            onKeyDown={onSearchKey}
          />
          <button type="button" className="button icon-button" aria-label="Close command palette" onClick={close}>
            <X size={18} aria-hidden="true" />
          </button>
        </div>
        <ul id="command-results" className="command-results" role="listbox" aria-label="Commands">
          {results.map(({ to, label, icon: Icon }, resultIndex) => (
            <li key={to} id={`command-${resultIndex}`} role="option" aria-selected={resultIndex === index} onClick={() => choose(to)}>
              <Icon size={17} aria-hidden="true" />{label}
              <ArrowUpRight size={15} aria-hidden="true" className="command-arrow" />
            </li>
          ))}
        </ul>
        {results.length === 0 && <p className="command-empty" role="status">No matching commands.</p>}
      </dialog>
    </>
  );
}
