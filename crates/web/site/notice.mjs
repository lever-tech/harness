// The status slot's word for a moment: what the coordinator said, for as long
// as it said to keep it, and nothing once that is up — so what stands under it
// (the connection's own word, the stream's) is what a person reads again.
//
// No DOM and no clock of its own: the page hands it the time, and how long a
// word stands is the state's to say.

export class Slot {
  constructor() {
    // The saying on show, and the instant it is up. The number is the
    // coordinator's: the same words said again are another saying, and start
    // their time again.
    this.id = null;
    this.until = 0;
  }

  /**
   * What the slot says at `now`, on the page's own clock: the notice the state
   * carries while the time it stands for has not run out, and nothing once it
   * has. A notice said without a time stands until another takes its place.
   */
  said(notice, now) {
    const id = notice?.id ?? null;

    if (id !== this.id) {
      this.id = id;
      // A word said without a time of its own stands until another takes its
      // place: nothing is invented for it here.
      const stands = Number.isFinite(notice?.in_ms) ? notice.in_ms : Infinity;

      this.until = id === null ? 0 : now + stands;
    }

    if (id === null || now >= this.until) return null;

    return notice;
  }

  /**
   * When the word standing at `now` is up, on the page's own clock: nothing
   * where nothing stands, and nothing where no time was given for the one that
   * does — that word stands until another takes its place, and is no timer's.
   */
  due(now) {
    if (this.id === null || now >= this.until) return null;

    return Number.isFinite(this.until) ? this.until : null;
  }
}
