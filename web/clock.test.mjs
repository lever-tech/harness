// Virtual monotonic and wall time, with no ambient timer or clock reads.
export class Clock {
  time = 0;
  serial = 0;
  timers = new Map();
  now = () => this.time;
  wall = () => this.time;
  random = () => 1;
  setTimeout = (fn, delay) => {
    const id = ++this.serial;
    this.timers.set(id, { at: this.time + delay, fn });
    return id;
  };
  clearTimeout = id => this.timers.delete(id);
  tick(ms) {
    const end = this.time + ms;
    for (;;) {
      let next;
      for (const [id, timer] of this.timers) {
        if (timer.at <= end && (!next || timer.at < next[1].at)) next = [id, timer];
      }
      if (!next) break;
      this.time = next[1].at;
      this.timers.delete(next[0]);
      next[1].fn();
    }
    this.time = end;
  }
}
