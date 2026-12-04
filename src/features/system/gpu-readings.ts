import type { GpuDevice, GpuSnapshot } from '../../ipc/system';

export const gpuFields = [
  'utilizationPercent', 'memoryUsedBytes', 'memoryTotalBytes', 'temperatureCelsius', 'powerWatts', 'clockMhz',
] as const;
export type GpuField = typeof gpuFields[number];

type Verified = { value: number; sampledAt: string };
export type GpuDeviceView = {
  device: GpuDevice;
  verified: Partial<Record<GpuField, Verified>>;
  verifiedEngines: Partial<Record<string, Verified>>;
};

export type GpuHistoryPoint = {
  sampledAt: string;
  gapBefore: boolean;
  devices: GpuDevice[];
};

export type GpuMonitorData = {
  snapshot: GpuSnapshot | null;
  devices: GpuDeviceView[];
  history: GpuHistoryPoint[];
  awaitingFresh: boolean;
  failure: string | null;
};

export const emptyGpu: GpuMonitorData = {
  snapshot: null, devices: [], history: [], awaitingFresh: true, failure: null,
};

export function recordGpu(data: GpuMonitorData, snapshot: GpuSnapshot, gapBefore: boolean, limit: number): GpuMonitorData {
  if (data.snapshot?.sampledAt === snapshot.sampledAt) return data;
  const previous = new Map(data.devices.map((view) => [view.device.id, view]));
  const devices = snapshot.issue ? data.devices : snapshot.devices.map((sample) => {
    const last = previous.get(sample.id);
    const sleeping = sample.utilizationPercent.issue === 'sleeping';
    const device: GpuDevice = sleeping && last ? {
      ...sample,
      memoryKind: sample.memoryKind ?? last.device.memoryKind,
      engines: last.device.engines?.map((engine) => ({
        ...engine, utilizationPercent: { value: null, issue: 'sleeping' },
      })),
    } : sample;
    const verified = { ...last?.verified };
    for (const field of gpuFields) {
      const reading = device[field];
      if (reading && reading.value !== null) verified[field] = { value: reading.value, sampledAt: snapshot.sampledAt };
    }
    const verifiedEngines: GpuDeviceView['verifiedEngines'] = Object.create(null);
    for (const engine of device.engines ?? []) {
      const value = engine.utilizationPercent.value;
      verifiedEngines[engine.id] = value !== null
        ? { value, sampledAt: snapshot.sampledAt }
        : last?.verifiedEngines[engine.id];
    }
    return { device, verified, verifiedEngines };
  });
  return {
    snapshot,
    devices,
    awaitingFresh: false,
    failure: null,
    history: [...data.history.slice(-(limit - 1)), { sampledAt: snapshot.sampledAt, devices: snapshot.devices, gapBefore }],
  };
}
