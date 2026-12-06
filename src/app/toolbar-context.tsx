import { createContext, useCallback, useContext, useEffect, useMemo, useRef, useState, type ReactNode, type Ref } from 'react';
import { createPortal } from 'react-dom';
import type { HostPlatform } from '../ipc/linux';
import { CommandPalette } from './command-palette';
import type { WindowAttention } from './window-attention';

const ToolbarContext = createContext<{
  view: HTMLDivElement | null;
  actions: HTMLDivElement | null;
  attention: WindowAttention;
  registrationRequested: boolean;
  consumeRegistration: () => boolean;
} | null>(null);

export function ToolbarProvider({ title, path, platform, attention, toggleSidebar, focusRef, children }: {
  title: string;
  path: string;
  platform?: HostPlatform;
  attention: WindowAttention;
  toggleSidebar: () => void;
  focusRef: Ref<HTMLDivElement>;
  children: ReactNode;
}) {
  const [view, setView] = useState<HTMLDivElement | null>(null);
  const [actions, setActions] = useState<HTMLDivElement | null>(null);
  const [registrationRequested, setRegistrationRequested] = useState(false);
  const pending = useRef(false);
  const requestRegistration = useCallback(() => {
    pending.current = true;
    setRegistrationRequested(true);
  }, []);
  const consumeRegistration = useCallback(() => {
    if (!pending.current) return false;
    pending.current = false;
    setRegistrationRequested(false);
    return true;
  }, []);
  useEffect(() => { if (path !== '/workspace') consumeRegistration(); }, [path, consumeRegistration]);
  const slots = useMemo(() => ({ view, actions, attention, registrationRequested, consumeRegistration }),
    [view, actions, attention, registrationRequested, consumeRegistration]);

  const refreshAction = useCallback(() => actions?.querySelector<HTMLButtonElement>(
    '[data-workbench-refresh]:not(:disabled):not([aria-disabled="true"])',
  ), [actions]);

  useEffect(() => {
    function onShortcut(event: KeyboardEvent) {
      if (event.defaultPrevented || event.isComposing || !event.ctrlKey || event.altKey || event.metaKey ||
        event.shiftKey || event.key.toLowerCase() !== 'r') return;
      event.preventDefault();
      if (!event.repeat && !document.querySelector('dialog[open]')) refreshAction()?.click();
    }
    window.addEventListener('keydown', onShortcut);
    return () => window.removeEventListener('keydown', onShortcut);
  }, [refreshAction]);

  return (
    <ToolbarContext.Provider value={slots}>
      <header className="toolbar">
        <div className="toolbar-context" ref={focusRef}>
          <div className="toolbar-view" ref={setView} />
          <h1 className="toolbar-fallback" tabIndex={-1}>{title}</h1>
        </div>
        <div className="toolbar-actions" ref={setActions} />
        <CommandPalette platform={platform} refreshAction={refreshAction} requestRegistration={requestRegistration} toggleSidebar={toggleSidebar} />
      </header>
      {children}
    </ToolbarContext.Provider>
  );
}

export function useWorkbenchAttention() {
  return useContext(ToolbarContext)?.attention ?? 'hidden';
}

export function usePendingProjectRegistration() {
  const toolbar = useContext(ToolbarContext);
  return toolbar?.registrationRequested ? toolbar.consumeRegistration : undefined;
}

export function ToolbarSlot({ title, badge, children }: { title: string; badge?: ReactNode; children?: ReactNode }) {
  const slots = useContext(ToolbarContext);
  const view = <><h1 tabIndex={-1}>{title}</h1>{badge != null && <span className="toolbar-badge tabular">{badge}</span>}</>;

  if (!slots) {
    return <div className="standalone-toolbar"><div className="toolbar-view">{view}</div>{children}</div>;
  }

  return <>{slots.view && createPortal(view, slots.view)}{slots.actions && createPortal(children, slots.actions)}</>;
}
