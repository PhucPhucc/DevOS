import type { ProcessesSnapshot, SystemDataIssue, SystemProcess } from '../../ipc/system';

export type VerifiedProcesses = {
  processes: SystemProcess[];
  sampledAt: string;
  truncated: boolean;
  issue: SystemDataIssue | null;
};

export type ProcessMonitorData = {
  snapshot: ProcessesSnapshot | null;
  verified: VerifiedProcesses | null;
  awaitingFresh: boolean;
  failure: string | null;
};

export const emptyProcesses: ProcessMonitorData = {
  snapshot: null,
  verified: null,
  awaitingFresh: true,
  failure: null,
};

export function recordProcesses(data: ProcessMonitorData, snapshot: ProcessesSnapshot): ProcessMonitorData {
  if (data.snapshot?.sampledAt === snapshot.sampledAt) return data;
  const verified = snapshot.status === 'ready' && snapshot.processes !== null
    ? {
        processes: snapshot.processes,
        sampledAt: snapshot.sampledAt,
        truncated: snapshot.truncated,
        issue: snapshot.issue,
      }
    : data.verified;
  return {
    snapshot,
    verified,
    awaitingFresh: false,
    failure: null,
  };
}
