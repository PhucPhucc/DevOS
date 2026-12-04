import { StorageStatus } from '../components/ui/storage-status';
import { storageFeedback, useSettingsStorage } from '../features/settings/settings-storage';
import { useSystemMonitorCadence } from '../features/system/system-provider';
import type { WindowAttention } from './window-attention';

export const samplingLabels = { focused: 'Live · 2s', unfocused: 'Slow · 5s', hidden: 'Paused' };

export function StatusBar({ polling, attention, system }: { polling: boolean; attention: WindowAttention; system: boolean }) {
  const { capability } = useSettingsStorage();
  const cadence = useSystemMonitorCadence();
  return (
    <footer className="status-bar" aria-label="Workbench status">
      <div className="status-bar-left">
        <StorageStatus feedback={storageFeedback(capability)} compact />
        <span className="status-bar-sampling tabular" title="View sampling cadence">
          {system ? cadence : polling ? samplingLabels[attention] : 'On demand'}
        </span>
      </div>
      <span className="status-bar-shortcut"><kbd>Ctrl+K</kbd> Commands</span>
    </footer>
  );
}
