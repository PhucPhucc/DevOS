import { useCallback, useEffect, useId, useRef, useState, type KeyboardEvent } from 'react';
import { useRouter } from '@tanstack/react-router';
import { useQueryClient } from '@tanstack/react-query';
import { Folder, FolderPlus, PanelLeft, RefreshCw, Search, X, type LucideIcon } from 'lucide-react';
import { displayPath, workspaceProjects } from '../features/workspace/workspace-data';
import { linuxOsQueryKey, type HostPlatform, type OsInfo } from '../ipc/linux';
import type { Project } from '../ipc/workspace';
import { resolveRouteLabel, routes } from './navigation';

type Command = { id: string; label: string; detail?: string; shortcut?: string; icon: LucideIcon; run: () => void };

export function CommandPalette({ platform, refreshAction, requestRegistration, toggleSidebar }: {
  platform?: HostPlatform;
  refreshAction: () => HTMLButtonElement | null | undefined;
  requestRegistration: () => void;
  toggleSidebar: () => void;
}) {
  const router = useRouter();
  const client = useQueryClient();
  const id = useId();
  const dialog = useRef<HTMLDialogElement>(null);
  const input = useRef<HTMLInputElement>(null);
  const trigger = useRef<HTMLButtonElement>(null);
  const opener = useRef<HTMLElement | null>(null);
  const restoreFocus = useRef(true);
  const [search, setSearch] = useState('');
  const [index, setIndex] = useState(0);
  const [projects, setProjects] = useState<Project[]>([]);
  const [canRefresh, setCanRefresh] = useState(false);

  const open = useCallback((origin?: HTMLElement) => {
    if (!dialog.current || document.querySelector('dialog[open]')) return;
    opener.current = origin ?? (document.activeElement instanceof HTMLElement ? document.activeElement : null);
    restoreFocus.current = true;
    setProjects(client.getQueryData(workspaceProjects.queryKey)?.projects ?? []);
    setCanRefresh(Boolean(refreshAction()));
    setSearch('');
    setIndex(0);
    dialog.current.showModal();
    input.current?.focus();
  }, [client, refreshAction]);

  const hostPlatform = platform ?? client.getQueryData<OsInfo>(linuxOsQueryKey)?.platform;
  const groups: { label: string; commands: Command[] }[] = [
    { label: 'Navigation', commands: routes.map((route, position) => ({
      id: route.to, label: resolveRouteLabel(route, hostPlatform), icon: route.icon, shortcut: 'Ctrl+' + (position + 1),
      run: () => { void router.navigate({ to: route.to }); },
    })) },
    { label: 'Quick Actions', commands: [
      { id: 'register', label: 'Register project…', icon: FolderPlus, run: () => {
        if (router.state.location.pathname === '/workspace') requestRegistration();
        else void router.navigate({ to: '/workspace', search: {} }).then(() => {
          if (router.state.location.pathname === '/workspace') requestRegistration();
        });
      } },
      ...(canRefresh ? [{ id: 'refresh', label: 'Refresh current view', icon: RefreshCw, shortcut: 'Ctrl+R',
        run: () => refreshAction()?.click() }] : []),
      { id: 'sidebar', label: 'Toggle sidebar', icon: PanelLeft, run: toggleSidebar },
    ] },
    { label: 'Projects', commands: projects.map((project) => ({
      id: project.id, label: displayPath(project.name), detail: displayPath(project.canonicalPath), icon: Folder,
      run: () => { void router.navigate({ to: '/workspace', search: { project: project.id } }); },
    })) },
  ];

  const query = search.trim().toLowerCase();
  const matching = groups.map(({ label, commands }) => ({
    label, commands: commands.filter((command) =>
      [command.label, command.detail, command.shortcut].some((value) => value?.toLowerCase().includes(query))),
  })).filter(({ commands }) => commands.length);
  const results = matching.flatMap(({ commands }) => commands);
  const active = results[index];
  const optionId = (position: number) => id + '-option-' + position;

  useEffect(() => {
    function onShortcut(event: globalThis.KeyboardEvent) {
      if (!event.defaultPrevented && !event.isComposing && !event.repeat && event.ctrlKey && !event.altKey &&
        !event.shiftKey && !event.metaKey && event.key.toLowerCase() === 'k' && !document.querySelector('dialog[open]')) {
        event.preventDefault();
        open();
      }
    }
    window.addEventListener('keydown', onShortcut);
    return () => window.removeEventListener('keydown', onShortcut);
  }, [open]);

  useEffect(() => {
    if (dialog.current?.open) document.getElementById(id + '-option-' + index)?.scrollIntoView({ block: 'nearest' });
  }, [id, index, search]);

  function choose(command: Command) {
    restoreFocus.current = command.id === 'sidebar' || command.id === 'refresh';
    dialog.current?.close();
    command.run();
  }

  function onSearchKey(event: KeyboardEvent<HTMLInputElement>) {
    if (event.nativeEvent.isComposing || results.length === 0) return;
    if (event.key === 'ArrowDown' || event.key === 'ArrowUp') {
      event.preventDefault();
      const direction = event.key === 'ArrowDown' ? 1 : -1;
      setIndex((current) => (current + direction + results.length) % results.length);
    } else if (event.key === 'Enter' && active) {
      event.preventDefault();
      choose(active);
    }
  }

  let position = 0;
  return (
    <>
      <button ref={trigger} type="button" className="button command-trigger" aria-haspopup="dialog"
        aria-keyshortcuts="Control+k" onClick={(event) => open(event.currentTarget)}>
        <Search size={16} aria-hidden="true" />
        <span>Commands</span>
        <kbd aria-hidden="true">Ctrl+K</kbd>
      </button>
      <dialog ref={dialog} className="command-palette" aria-labelledby={id + '-title'} onClose={() => {
        if (restoreFocus.current) (opener.current?.isConnected ? opener.current : trigger.current)?.focus();
      }}>
        <h2 id={id + '-title'} className="sr-only">Command palette</h2>
        <div className="command-search">
          <Search size={19} aria-hidden="true" />
          <input ref={input} type="text" role="combobox" aria-label="Find a command"
            aria-controls={id + '-results'} aria-expanded="true" aria-autocomplete="list"
            aria-activedescendant={active ? optionId(index) : undefined}
            placeholder="Go to or run…" value={search}
            onChange={(event) => { setSearch(event.target.value); setIndex(0); }} onKeyDown={onSearchKey} />
          <button type="button" className="button icon-button" aria-label="Close command palette" onClick={() => dialog.current?.close()}>
            <X size={18} aria-hidden="true" />
          </button>
        </div>
        <ul id={id + '-results'} className="command-results" role="listbox" aria-label="Commands">
          {matching.map(({ label, commands }, groupIndex) => {
            const groupId = id + '-group-' + groupIndex;
            return (
              <li key={label} role="presentation">
                <p id={groupId} className="command-group-title">{label}</p>
                <ul role="group" aria-labelledby={groupId}>
                  {commands.map((command) => {
                    const current = position++;
                    const Icon = command.icon;
                    return (
                      <li key={command.id} id={optionId(current)} role="option" aria-selected={current === index} onClick={() => choose(command)}>
                        <Icon size={16} aria-hidden="true" />
                        <span className="command-label">
                          <span>{command.label}</span>
                          {command.detail && <span className="command-detail" title={command.detail}>{command.detail}</span>}
                        </span>
                        <kbd>{command.shortcut ?? 'Enter'}</kbd>
                      </li>
                    );
                  })}
                </ul>
              </li>
            );
          })}
        </ul>
        {results.length === 0 && <p className="command-empty" role="status">No matching commands.</p>}
      </dialog>
    </>
  );
}
