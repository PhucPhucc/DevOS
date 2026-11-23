export type PollClock = {
  elapsed: () => number;
  schedule: (run: () => void, delay: number) => () => void;
};

export const pollClock: PollClock = {
  elapsed: () => performance.now(),
  schedule(run, delay) {
    const timer = setTimeout(run, delay);
    return () => clearTimeout(timer);
  },
};

type PollOptions = {
  interval: number;
  sample: (isCurrent: () => boolean) => Promise<boolean>;
  onAttention: (active: boolean) => void;
  onStart?: () => void;
};

export class AttentionPoll {
  private active = false;
  private generation = 0;
  private timer: (() => void) | null = null;
  private flight: Promise<void> | null = null;
  private lastSampleStartedAt: number | null = null;
  private interval: number;

  constructor(private readonly options: PollOptions, private readonly clock = pollClock) {
    this.interval = options.interval;
  }

  setActive(active: boolean) {
    if (this.active === active) return;
    this.active = active;
    this.generation++;
    this.timer?.();
    this.timer = null;
    this.lastSampleStartedAt = null;
    this.options.onAttention(active);
    if (active && !this.flight) this.schedule(0);
  }

  setInterval(interval: number) {
    if (this.interval === interval) return;
    this.interval = interval;
    if (this.active && !this.flight && this.lastSampleStartedAt !== null) this.scheduleNext();
  }

  refresh = () => {
    if (!this.active) return Promise.resolve();
    if (this.flight) return this.flight;

    this.timer?.();
    this.timer = null;
    const started = this.clock.elapsed();
    const generation = this.generation;
    const isCurrent = () => this.generation === generation;
    this.options.onStart?.();

    this.flight = this.options.sample(isCurrent).then((newSample) => {
      this.flight = null;
      if (!this.active) return;
      const now = this.clock.elapsed();
      if (!isCurrent()) {
        this.schedule(0);
        return;
      }
      const previous = this.lastSampleStartedAt;
      if (newSample || previous === null || previous + this.interval <= now) {
        this.lastSampleStartedAt = started;
      }
      this.scheduleNext();
    });
    return this.flight;
  };

  private scheduleNext() {
    const now = this.clock.elapsed();
    this.schedule(Math.max(0, (this.lastSampleStartedAt ?? now) + this.interval - now));
  }

  private schedule(delay: number) {
    this.timer?.();
    this.timer = this.clock.schedule(() => {
      this.timer = null;
      void this.refresh();
    }, delay);
  }
}
