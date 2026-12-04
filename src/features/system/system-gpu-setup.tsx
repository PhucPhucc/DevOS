import { useQuery } from '@tanstack/react-query';
import { useCallback, useId, useState, type RefObject } from 'react';
import { getOsInfo, linuxOsQueryKey } from '../../ipc/linux';
import type { GpuDevice } from '../../ipc/system';

type IntelAccessIssue = NonNullable<GpuDevice['intelCounterAccess']>;

const explanations: Record<IntelAccessIssue, string> = {
  helperMissing: 'The optional Intel GPU helper is missing.',
  accountNotAuthorized: 'This Linux account is outside the Intel GPU helper group.',
  helperUnavailable: 'DevOS could not use the Intel GPU helper.',
};

const distributions = {
  fedora: { name: 'Fedora', format: 'RPM (.rpm)', manager: 'DNF' },
  debian: { name: 'Ubuntu / Debian', format: 'DEB (.deb)', manager: 'APT' },
  arch: { name: 'Arch Linux', format: 'Arch (.pkg.tar.zst)', manager: 'pacman' },
} as const;

type DistributionFamily = keyof typeof distributions;

export function intelCompanionFamily(id: string | null | undefined): DistributionFamily | undefined {
  switch (id) {
    case 'fedora': return 'fedora';
    case 'ubuntu':
    case 'debian': return 'debian';
    case 'arch': return 'arch';
    default: return undefined;
  }
}

export function IntelGpuSetup({ issue, focusTarget }: {
  issue: IntelAccessIssue;
  focusTarget: RefObject<HTMLHeadingElement | null>;
}) {
  const [open, setOpen] = useState(false);
  const id = useId();
  const keepFocus = useCallback((element: HTMLElement | null) => {
    if (!element) return;
    return () => {
      if (element.contains(element.ownerDocument.activeElement)) focusTarget.current?.focus();
    };
  }, [focusTarget]);

  return <aside className="gpu-setup" aria-label="Intel GPU setup" ref={keepFocus}>
    <div className="gpu-setup-summary">
      <p role="status">{explanations[issue]}</p>
      <button type="button" className="button secondary-button" aria-expanded={open} aria-controls={id}
        onClick={() => setOpen(!open)}>Setup guide</button>
    </div>
    <div id={id} className="gpu-setup-details" hidden={!open}>
      {open && <>
        {issue === 'helperMissing' && <>
          <IntelCompanionPackage />
          <p>Ask an administrator to add your Linux account to the <code>devos-gpu</code> group after installation. Sign out and back in after enrollment.</p>
        </>}
        {issue === 'accountNotAuthorized' && <p>
          Ask an administrator to add your Linux account to the <code>devos-gpu</code> group. Sign out and back in to apply the change.
        </p>}
        {issue === 'helperUnavailable' && <p>
          Ask an administrator to verify that the installed companion matches this DevOS version and that Linux allows the helper’s file capability.
        </p>}
        <p>Use <strong>Check again</strong> in the toolbar to read a new GPU sample after setup.</p>
      </>}
    </div>
  </aside>;
}

function IntelCompanionPackage() {
  const os = useQuery({
    queryKey: linuxOsQueryKey, queryFn: getOsInfo,
    staleTime: Infinity, refetchOnWindowFocus: false, refetchOnReconnect: false, retry: false,
  });
  const id = os.data?.distribution.status === 'ready' ? os.data.distribution.id : undefined;
  const detected = intelCompanionFamily(id);
  const [selected, setSelected] = useState<DistributionFamily | ''>('');
  const family = detected ?? selected;

  return <>
    <p>Get the optional <code>devos-intel-gpu</code> package for this DevOS version.</p>
    {os.isPending ? <p role="status">Reading Linux distribution…</p> : !detected && <label className="gpu-setup-distro">
      Linux distribution
      <select className="button secondary-button" value={selected} onChange={(event) => {
        const family = event.currentTarget.value;
        setSelected(family === 'fedora' || family === 'debian' || family === 'arch' ? family : '');
      }}>
        <option value="">Select a distribution family</option>
        {Object.entries(distributions).map(([value, distro]) => <option key={value} value={value}>{distro.name}</option>)}
      </select>
    </label>}
    {family && <p>Ask an administrator to install the <strong>{distributions[family].format}</strong> package for {distributions[family].name} with {distributions[family].manager}.</p>}
  </>;
}
