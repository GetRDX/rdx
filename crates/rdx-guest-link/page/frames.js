// How pictures reach the canvas: JPEG pictures one decode at a time, the newest waiting picture
// next, and the host told which pictures the page is done with, whether JPEG or video. Also the
// figures the statistics popover shows.

/// What the page owes the host: which numbered pictures, JPEG or video, it is done with. The
/// host numbers both kinds in one sequence, 1 first and one more each picture.
///
/// `received(n)` is told of every numbered picture as it arrives, and `done(...numbers)` once
/// each is drawn, fails, or is never to be drawn. Then the page owes an `ack(n)`: "done with
/// every picture up to and including n", for the highest n whose received predecessors are all
/// done, so a picture still decoding is never claimed. Numbers only go up and none is sent
/// twice. Undefined numbers, from an older host that numbers none, are never acknowledged.
///
/// `isNewer(n)` says whether a picture is newer than every one drawn, and `drew(n)` that it was
/// drawn: a picture that comes out of its decoder after a newer one was drawn is not drawn over
/// it.
export function createLedger(ack) {
  const pending = new Set();
  let receivedUpTo = 0;
  let ackedUpTo = 0;
  let drawnUpTo = 0;

  return {
    received(number) {
      if (number !== undefined) {
        pending.add(number);
        receivedUpTo = Math.max(receivedUpTo, number);
      }
    },

    done(...numbers) {
      numbers.forEach((number) => pending.delete(number));
      const upTo = pending.size === 0 ? receivedUpTo : Math.min(...pending) - 1;
      if (upTo > ackedUpTo) {
        ackedUpTo = upTo;
        ack(upTo);
      }
    },

    isNewer: (number) => number === undefined || number > drawnUpTo,

    drew(number) {
      if (number !== undefined) {
        drawnUpTo = Math.max(drawnUpTo, number);
      }
    },
  };
}

/// Decodes and draws the JPEG pictures `push` is given.
///
/// At most one decode runs. A picture that arrives meanwhile waits in a single slot, and a newer
/// one replaces it: the replaced picture is never decoded, and is done. When a decode ends, the
/// slot is decoded next.
///
/// A picture is `{ number, width, height, bytes }`, `number` being undefined when the host
/// numbers none. `ledger` was told it was received; the pacer tells it when the picture is done:
/// drawn, failed to decode, or replaced.
///
/// `decode(bytes)` resolves to a bitmap or rejects; `draw(bitmap, picture)` is given only a
/// bitmap of the declared size while the link is not over; `isOver()` says whether it is;
/// `fail(error)` is told of a `draw` or acknowledgement that threw, and the pacer stops.
export function createPacer({ decode, draw, ledger, isOver, fail }) {
  let isBusy = false;
  let slot = null;

  async function finish(picture, bitmap) {
    if (bitmap && !isOver() && bitmap.width === picture.width && bitmap.height === picture.height) {
      draw(bitmap, picture);
    }
    bitmap?.close();
    ledger.done(picture.number);
  }

  async function run(first) {
    isBusy = true;
    try {
      for (let picture = first; picture; picture = isOver() ? null : takeSlot()) {
        let bitmap = null;
        try {
          bitmap = await decode(picture.bytes);
        } catch (_error) {
          // A picture the browser cannot decode is skipped, and still counts as done.
        }
        await finish(picture, bitmap);
      }
    } catch (error) {
      slot = null;
      fail(error);
    } finally {
      slot = null;
      isBusy = false;
    }
  }

  function takeSlot() {
    const next = slot;
    slot = null;
    return next;
  }

  return {
    push(picture) {
      if (isOver()) {
        return;
      }
      if (!isBusy) {
        run(picture);
        return;
      }
      // The picture still decoding is older and not done, so this acknowledges nothing yet.
      if (slot) {
        ledger.done(slot.number);
      }
      slot = picture;
    },
  };
}

const WINDOW_MS = 2000;
const BUCKET_MS = 50;
// One extra bucket beyond WINDOW_MS / BUCKET_MS avoids wrap collision at the exact boundary.
const BUCKETS = WINDOW_MS / BUCKET_MS + 1;
/// A rate over less than this is too noisy to show: the first moments read as a burst.
const MIN_SPAN_MS = 500;
const DECODES_KEPT = 8;

/// The figures of one session: pictures drawn and bytes received over the last couple of
/// seconds, the last few decode times, and the size and codec of the last picture drawn.
/// Uses a fixed time-bucketed ring buffer so per-chunk and per-datagram updates stay O(1)
/// with zero heap allocations even while the statistics popover is closed.
export function createStats() {
  const bucketSlot = new Float64Array(BUCKETS).fill(-Infinity);
  const bucketBytes = new Float64Array(BUCKETS);
  const bucketDrawn = new Uint32Array(BUCKETS);
  const decodes = new Float64Array(DECODES_KEPT);
  let decodeAt = 0;
  let decodeCount = 0;
  let size = null;
  let codec = null;
  let started = null;

  function bucketFor(now) {
    const slot = Math.floor(now / BUCKET_MS);
    const index = ((slot % BUCKETS) + BUCKETS) % BUCKETS;
    if (bucketSlot[index] !== slot) {
      bucketSlot[index] = slot;
      bucketBytes[index] = 0;
      bucketDrawn[index] = 0;
    }
    return index;
  }

  return {
    received(bytes, now) {
      started ??= now;
      bucketBytes[bucketFor(now)] += bytes;
    },

    decoded(ms) {
      decodes[decodeAt] = ms;
      decodeAt = (decodeAt + 1) % DECODES_KEPT;
      if (decodeCount < DECODES_KEPT) decodeCount += 1;
    },

    drawn(now, width, height, drawnCodec) {
      started ??= now;
      bucketDrawn[bucketFor(now)] += 1;
      size = { width, height };
      codec = drawnCodec;
    },

    snapshot(now) {
      if (started === null) {
        return { framesPerSecond: null, megabitsPerSecond: null, decodeMs: null, width: null, height: null, codec: null };
      }
      const from = Math.max(started - 1, now - WINDOW_MS);
      const currentSlot = Math.floor(now / BUCKET_MS);
      const minSlot = now - started >= WINDOW_MS
        ? currentSlot - (WINDOW_MS / BUCKET_MS - 1)
        : Math.floor(started / BUCKET_MS);
      let bytes = 0;
      let drawn = 0;
      for (let i = 0; i < BUCKETS; i += 1) {
        const slot = bucketSlot[i];
        if (slot >= minSlot && slot <= currentSlot && (slot + 1) * BUCKET_MS > from) {
          bytes += bucketBytes[i];
          drawn += bucketDrawn[i];
        }
      }
      const seconds = Math.max(now - Math.max(started, from), MIN_SPAN_MS) / 1000;
      let decodeSum = 0;
      for (let i = 0; i < decodeCount; i += 1) decodeSum += decodes[i];
      return {
        framesPerSecond: drawn / seconds,
        megabitsPerSecond: (bytes * 8) / seconds / 1_000_000,
        decodeMs: decodeCount === 0 ? null : decodeSum / decodeCount,
        width: size?.width ?? null,
        height: size?.height ?? null,
        codec,
      };
    },
  };
}
