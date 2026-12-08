import { useMutation } from '@tanstack/react-query';
import { useEffect, useRef, useState, type MutableRefObject } from 'react';
import { DataTable, type DataColumn } from '../../components/ui/data-table';
import { EmptyState } from '../../components/ui/empty-state';
import { ErrorState } from '../../components/ui/error-state';
import { InspectorPane, SplitPane } from '../../components/ui/split-pane';
import { createConfigBackup, previewConfigRestore, previewDotfile, restoreConfigBackup, type ConfigBackup, type CreateBackupResult, type DotfilePreview, type DotfileRestorePreview, type DotfileTarget, type RestoreBackupResult } from '../../ipc/linux';
import type { IpcError } from '../../ipc/settings';
import { SampleTime } from './inventory-display';

const backupColumns: DataColumn<ConfigBackup>[] = [
  { id: 'file', label: 'File', render: (backup) => <span className="selectable">{backup.originalPath}</span> },
  { id: 'date', label: 'Saved', render: (backup) => <SampleTime sampledAt={backup.createdAt} /> },
  { id: 'size', label: 'Size', render: (backup) => `${backup.sizeBytes.toLocaleString()} B` },
];

export function LinuxDotfiles({ visible, backups, onCreated, refreshRef, onPendingChange }: {
  visible: boolean;
  backups?: ConfigBackup[];
  onCreated: () => Promise<unknown>;
  refreshRef?: MutableRefObject<(() => Promise<unknown>) | null>;
  onPendingChange?: (pending: boolean) => void;
}) {
  const [target, setTarget] = useState<DotfileTarget>('niri');
  const previewTrigger = useRef<HTMLButtonElement>(null);
  const restoreTrigger = useRef<HTMLButtonElement>(null);
  const preview = useMutation<DotfilePreview, IpcError, DotfileTarget>({ mutationFn: previewDotfile, gcTime: 0 });
  const comparison = useMutation<DotfileRestorePreview, IpcError, string>({ mutationFn: previewConfigRestore, gcTime: 0 });
  const backup = useMutation<CreateBackupResult, IpcError, { target: DotfileTarget; checksum: string }>({
    mutationFn: ({ target, checksum }) => createConfigBackup(target, checksum),
    onSuccess: (result) => result.outcome === 'created' ? onCreated() : undefined,
  });
  const restore = useMutation<RestoreBackupResult, IpcError, { id: string; revision: string }>({
    mutationFn: ({ id, revision }) => restoreConfigBackup(id, revision),
    onSuccess: (result) => { if (result.outcome !== 'cancelled') comparison.reset(); },
    onSettled: (result) => result?.outcome === 'cancelled' ? undefined : onCreated(),
  });
  const pending = preview.isPending || backup.isPending || comparison.isPending || restore.isPending;

  useEffect(() => {
    onPendingChange?.(pending);
    return () => onPendingChange?.(false);
  }, [onPendingChange, pending]);

  useEffect(() => {
    if (!refreshRef) return;
    refreshRef.current = async () => {
      if (!visible || pending) return;
      if ((comparison.data || comparison.isError) && comparison.variables) {
        restore.reset();
        await comparison.mutateAsync(comparison.variables).catch(() => undefined);
      } else if (preview.data || preview.isError) {
        backup.reset();
        await preview.mutateAsync(target).catch(() => undefined);
      }
    };
    return () => {
      refreshRef.current = null;
    };
  }, [refreshRef, visible, pending, target, comparison, restore, preview, backup]);

  function closePreview() {
    const trigger = comparison.data ? restoreTrigger.current : previewTrigger.current;
    preview.reset();
    comparison.reset();
    trigger?.focus();
  }

  return <section className="linux-dotfiles" aria-label="Dotfiles" onKeyDown={(event) => {
    if (event.key === 'Escape' && (preview.data || comparison.data) && !pending && !event.defaultPrevented) {
      event.preventDefault();
      closePreview();
    }
  }}>
    <div className="dotfile-actions-bar" role="group" aria-label="Dotfile actions">
      <select className="button secondary-button" aria-label="Dotfile" value={target} disabled={pending}
        onChange={(event) => {
          setTarget(event.currentTarget.value === 'foot' ? 'foot' : 'niri');
          preview.reset(); backup.reset(); comparison.reset(); restore.reset();
        }}>
        <option value="niri">niri/config.kdl</option>
        <option value="foot">foot/foot.ini</option>
      </select>
      <button ref={previewTrigger} className="button secondary-button" type="button" disabled={!visible || pending}
        onClick={() => { backup.reset(); comparison.reset(); restore.reset(); preview.mutate(target); }}>Preview</button>
      <button className="button secondary-button" type="button" disabled={!visible || pending || !preview.data}
        onClick={() => { if (preview.data) backup.mutate({ target, checksum: preview.data.sha256 }); }}>Create backup</button>
      {comparison.data && <button className="button secondary-button" type="button"
        disabled={!visible || pending || comparison.data.alreadyMatches}
        onClick={() => {
          if (comparison.data && comparison.variables) restore.mutate({ id: comparison.variables, revision: comparison.data.revision });
        }}>Restore</button>}
    </div>
    {preview.isError && <ErrorState message={preview.error.message} />}
    {backup.isError && <ErrorState message={backup.error.message} />}
    {comparison.isError && <ErrorState message={comparison.error.message} />}
    {restore.isError && <ErrorState message={restore.error.message} />}
    {pending && <p className="linux-inventory-status" role="status">{restore.isPending ? 'Restore in progress…'
      : backup.isPending ? 'Backup in progress…' : 'Reading preview…'}</p>}
    {backup.data && <p className="linux-inventory-status" role="status">{backup.data.outcome === 'created' ? 'Backup saved.' : 'Backup cancelled.'}</p>}
    {restore.data && <RestoreNotice result={restore.data} />}
    <SplitPane inspector={comparison.data ? <InspectorPane label="Restore preview" onClose={pending ? undefined : closePreview}>
      <RestoreComparison key={comparison.data.revision} preview={comparison.data} />
    </InspectorPane> : preview.data && <InspectorPane label="Dotfile preview" onClose={pending ? undefined : closePreview}>
      <DotfilePreviewContent preview={preview.data} />
    </InspectorPane>}>
      {backups && <BackupHistory backups={backups} disabled={!visible || pending} onPreview={(id, trigger) => {
        restoreTrigger.current = trigger;
        preview.reset(); backup.reset(); restore.reset();
        comparison.mutate(id);
      }} />}
    </SplitPane>
  </section>;
}

export function DotfilePreviewContent({ preview, showPath = true }: { preview: DotfilePreview; showPath?: boolean }) {
  return <div className="linux-dotfile-preview">
    {showPath && <><h2>Preview</h2><p className="selectable">{preview.path}</p></>}
    <p className="muted">{preview.sizeBytes.toLocaleString()} B · SHA-256 <code className="selectable">{preview.sha256}</code></p>
    {preview.redacted && <p className="muted">Detected secrets are hidden in this preview. The backup contains the original bytes.</p>}
    {preview.truncated && <p className="muted">Preview shortened to fit the display limit.</p>}
    <pre className="selectable">{preview.content || 'Empty file'}</pre>
  </div>;
}

export function PortableDotfileBackups({ backups }: { backups: ConfigBackup[] }) {
  return <section className="linux-dotfiles" aria-label="Dotfile backups">
    <p className="linux-inventory-status muted">
      Read-only portable Linux dotfile backup metadata from SQLite storage. Preview, backup, and restore are only available on Linux.
    </p>
    <SplitPane>
      <BackupHistory backups={backups} />
    </SplitPane>
  </section>;
}

export function BackupHistory({ backups, disabled, onPreview }: {
  backups: ConfigBackup[]; disabled?: boolean; onPreview?: (id: string, trigger: HTMLButtonElement) => void;
}) {
  const columns = onPreview ? [...backupColumns, {
    id: 'actions', label: 'Action', render: (backup: ConfigBackup) => <button className="button secondary-button"
      type="button" disabled={disabled} aria-label={`Preview restore of ${backup.originalPath} saved at ${backup.createdAt}`}
      onClick={(event) => onPreview(backup.id, event.currentTarget)}>Preview restore</button>,
  }] : backupColumns;
  return <section className="linux-backup-history" aria-label="Backup history">
    <h2>Backups</h2>
    {backups.length > 0 ? <DataTable label="Dotfile backups" columns={columns} rows={backups} getRowId={(backup) => backup.id} />
      : <EmptyState title="No backups yet" detail="Preview a configuration file to create its first backup." />}
  </section>;
}

export function RestoreComparison({ preview }: { preview: DotfileRestorePreview }) {
  const [side, setSide] = useState<'current' | 'backup'>(preview.current ? 'current' : 'backup');
  const selected = preview[side];
  return <div className="linux-dotfile-preview">
    <h2>Restore preview</h2>
    <p className="selectable">{preview.backup.path}</p>
    <p className="muted">{preview.alreadyMatches ? 'Current file matches this backup.' : preview.current
      ? 'The files have different SHA-256 checksums. DevOS will back up the current file before replacing it.'
      : 'The current file is missing. Restore will recreate it.'}</p>
    <div className="linux-unit-actions" role="group" aria-label="Restore comparison">
      <button type="button" className="button secondary-button" aria-pressed={side === 'current'} onClick={() => setSide('current')}>Current</button>
      <button type="button" className="button secondary-button" aria-pressed={side === 'backup'} onClick={() => setSide('backup')}>Backup</button>
    </div>
    {selected ? <DotfilePreviewContent preview={selected} showPath={false} /> : <p className="muted">Current file missing.</p>}
  </div>;
}

export function RestoreNotice({ result }: { result: RestoreBackupResult }) {
  switch (result.outcome) {
    case 'restored': return <p className="linux-inventory-status" role="status">File restored and SHA-256 verified.</p>;
    case 'unchanged': return <p className="linux-inventory-status" role="status">Current file already matches the selected backup.</p>;
    case 'cancelled': return <p className="linux-inventory-status" role="status">Restore cancelled.</p>;
    case 'unverified': return <ErrorState message={result.recoveryPath
      ? `Restore could not be verified. The displaced file is preserved at ${result.recoveryPath}.`
      : 'Restore could not be verified. Check the current configuration and backup history.'} />;
  }
}
