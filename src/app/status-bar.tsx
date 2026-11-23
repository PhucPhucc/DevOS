import { StorageStatus } from '../components/ui/storage-status';
import { storageFeedback, useSettingsStorage } from '../features/settings/settings-storage';
import type { WindowAttention } from './window-attention';

export const samplingLabels = { focused: 'Live · 2s', unfocused: 'Slow · 5s', hidden: 'Paused' };

export function StatusBar({ polling, attention }: { polling: boolean; attention: WindowAttention }) {
  const { capability } = useSettingsStorage();
  return (
    <footer className="status-bar" aria-label="Workbench status">
      <div className="status-bar-left">
        <StorageStatus feedback={storageFeedback(capability)} compact />
        <span className="status-bar-sampling tabular" title="View sampling cadence">
          {polling ? samplingLabels[attention] : 'On demand'}
        </span>
      </div>
      <span className="status-bar-shortcut"><kbd>Ctrl+K</kbd> Commands</span>
    </footer>
  );
}
