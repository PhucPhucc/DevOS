import { useEffect, useRef, useState, type ComponentType, type KeyboardEvent, type ReactNode } from 'react';

export type ViewTabItem<Id extends string> = {
  id: Id;
  label: string;
  icon?: ComponentType<{ size?: number; 'aria-hidden'?: boolean | 'true' }>;
  count?: number;
  tabId?: string;
  panelId?: string;
};

export function ViewTabs<Id extends string>({
  label,
  tabs,
  activeTab,
  onSelect,
  trailing,
  className,
  tabClassName = 'view-tab',
}: {
  label: string;
  tabs: readonly ViewTabItem<Id>[];
  activeTab: Id;
  onSelect: (id: Id) => void;
  trailing?: ReactNode;
  className?: string;
  tabClassName?: string;
}) {
  const [focusedId, setFocusedId] = useState<Id>(activeTab);
  const buttons = useRef<Array<HTMLButtonElement | null>>([]);

  useEffect(() => {
    setFocusedId(activeTab);
  }, [activeTab]);

  const rawFocusedIndex = tabs.findIndex((tab) => tab.id === focusedId);
  const activeIndex = Math.max(0, tabs.findIndex((tab) => tab.id === activeTab));
  const focusedIndex = rawFocusedIndex >= 0 ? rawFocusedIndex : activeIndex;

  function onKeyDown(event: KeyboardEvent<HTMLDivElement>) {
    if (tabs.length === 0) return;
    const offsets: Record<string, number> = { ArrowLeft: -1, ArrowRight: 1 };
    const offset = offsets[event.key];
    const next = event.key === 'Home' ? 0 : event.key === 'End' ? tabs.length - 1
      : offset ? (focusedIndex + offset + tabs.length) % tabs.length : null;
    if (next === null) return;
    event.preventDefault();
    buttons.current[next]?.focus();
  }

  return (
    <div className={className ? `view-tabs-bar ${className}` : 'view-tabs-bar'}>
      <div
        className="view-tabs"
        role="tablist"
        aria-label={label}
        onKeyDown={onKeyDown}
        onBlur={(event) => {
          if (!event.currentTarget.contains(event.relatedTarget)) {
            setFocusedId(activeTab);
          }
        }}
      >
        {tabs.map((tab, index) => {
          const Icon = tab.icon;
          const selected = tab.id === activeTab;
          return (
            <button
              key={tab.id}
              id={tab.tabId}
              type="button"
              role="tab"
              className={tabClassName}
              aria-selected={selected}
              aria-controls={tab.panelId}
              tabIndex={index === focusedIndex ? 0 : -1}
              ref={(button) => {
                buttons.current[index] = button;
              }}
              onFocus={() => setFocusedId(tab.id)}
              onClick={() => {
                setFocusedId(tab.id);
                onSelect(tab.id);
              }}
            >
              {Icon && <Icon size={14} aria-hidden="true" />}
              {tab.count === undefined ? (
                tab.label
              ) : (
                <>
                  <span>{tab.label}</span>
                  <span className="view-tab-count tabular">{tab.count}</span>
                </>
              )}
            </button>
          );
        })}
      </div>
      {trailing ? <div className="view-tabs-trailing">{trailing}</div> : null}
    </div>
  );
}
