import { Link } from '@tanstack/react-router';
import { ArrowRight, Database, RefreshCw } from 'lucide-react';
import { StorageStatus } from '../../components/ui/storage-status';
import { storageFeedback, useSettingsStorage } from '../settings/settings-storage';

export function FoundationPage() {
  const { capability, refresh } = useSettingsStorage();
  const feedback = storageFeedback(capability);

  return (
    <>
      <div className="page-heading">
        <div>
          <h1 tabIndex={-1}>Foundation</h1>
          <p className="muted">Check whether DevOS can access its local settings.</p>
        </div>
        <button type="button" className="button secondary-button" onClick={() => void refresh()} disabled={capability.isFetching}>
          <RefreshCw size={15} aria-hidden="true" />Refresh status
        </button>
      </div>
      <section className="panel" aria-labelledby="storage-heading">
        <div className="panel-heading">
          <span className="panel-icon"><Database size={20} aria-hidden="true" /></span>
          <div>
            <h2 id="storage-heading">Settings storage</h2>
            <p className="muted">Local database for your DevOS preferences.</p>
          </div>
        </div>
        <div className="panel-body">
          <StorageStatus feedback={feedback} />
        </div>
        <footer className="panel-footer">
          <Link to="/settings" className="text-link">Open Settings <ArrowRight size={16} aria-hidden="true" /></Link>
        </footer>
      </section>
    </>
  );
}
