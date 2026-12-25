import assert from "node:assert/strict";
import { test } from "node:test";

import { createQualityController, displayRate, fitScale } from "../../page/quality.js";

const DEFAULTS = {
  manual: false,
  scale_permille: 1000,
  priority: 2,
  max_fps: 0,
  max_bitrate_kbps: 0,
  reduce_audio: true,
};

function harness() {
  const sent = [];
  const scheduled = [];
  const controller = createQualityController({
    defaults: DEFAULTS,
    preset: () => ({ ...DEFAULTS, manual: true, scale_permille: 700, max_fps: 60, reduce_audio: false }),
    send: (serial, settings) => sent.push({ serial, settings }),
    schedule: (run) => (scheduled.push(run), run),
    cancel: (run) => scheduled.splice(scheduled.indexOf(run), 1),
  });
  return { controller, sent, scheduled, runLast: () => scheduled.pop()?.() };
}

test("automatic settings wait for support and are negotiated again after reconnect", () => {
  const { controller, sent, scheduled, runLast } = harness();
  assert.equal(controller.flush(), false);
  controller.capability(false);
  assert.equal(scheduled.length, 0);
  assert.equal(controller.effective(), null);
  controller.capability(true);
  assert.equal(scheduled.length, 0, "the first request does not wait for the delay");
  assert.equal(controller.pending(), true);
  assert.equal(controller.effective(), null);
  assert.deepEqual(sent, [{ serial: 1, settings: DEFAULTS }]);
  controller.capability(true);
  assert.equal(scheduled.length, 0);
  controller.receive({ serial: 1, width: 1280, height: 720, fps: 30, bitrate_kbps: 4000 });
  assert.equal(controller.pending(), false);
  assert.deepEqual(controller.effective(), { serial: 1, width: 1280, height: 720, fps: 30, bitrate_kbps: 4000 });
  controller.disconnect();
  controller.reconnect();
  assert.equal(controller.effective(), null);
  assert.equal(controller.flush(), false);
  controller.capability(true);
  assert.deepEqual(sent[1], { serial: 2, settings: DEFAULTS });
});

test("changes wait and collapse to the newest complete request", () => {
  const { controller, sent, scheduled, runLast } = harness();
  controller.capability(true);
  controller.change({ priority: 4 });
  controller.change({ scale_permille: 650 });
  assert.equal(sent.length, 1, "only the first request went at once");
  assert.equal(scheduled.length, 1);
  runLast();
  assert.deepEqual(sent[1], { serial: 2, settings: { ...DEFAULTS, priority: 4, scale_permille: 650 } });
});

test("only the latest acknowledgement clears pending without replacing requested caps", () => {
  const { controller, sent, runLast } = harness();
  controller.capability(true);
  controller.change({ max_fps: 60, max_bitrate_kbps: 8000 });
  runLast();
  const applied = { serial: sent[1].serial, width: 1920, height: 1080, fps: 55, bitrate_kbps: 6200 };
  controller.receive(applied);
  controller.change({ max_fps: 30 });
  controller.receive({ ...applied, fps: 45, bitrate_kbps: 5000 });
  assert.equal(controller.pending(), true);
  assert.deepEqual(controller.effective(), applied);
  runLast();
  controller.receive({ ...applied, fps: 40, bitrate_kbps: 4500 });
  assert.equal(controller.pending(), true);
  assert.deepEqual(controller.effective(), applied);
  controller.receive({ serial: sent[2].serial, width: 1280, height: 720, fps: 28, bitrate_kbps: 4100 });
  assert.equal(controller.pending(), false);
  assert.deepEqual(controller.requested(), { ...DEFAULTS, max_fps: 30, max_bitrate_kbps: 8000 });
});

test("reconnect resends an explicit choice only after the new host offers quality", () => {
  const { controller, sent, runLast } = harness();
  controller.capability(true);
  controller.applyPreset("smooth-motion");
  runLast();
  controller.reconnect();
  assert.equal(controller.flush(), false);
  controller.capability(true);
  assert.equal(sent.length, 3);
  assert.deepEqual(sent[2].settings, sent[1].settings);
});

test("an old host cannot send settings, while local filtering stays available", () => {
  const { controller, sent } = harness();
  assert.equal(controller.change({ priority: 0 }), false);
  assert.equal(controller.setFilter("sharp"), true);
  assert.equal(controller.setFilter("nearest"), false);
  assert.equal(controller.filter(), "sharp");
  assert.deepEqual(sent, []);
});

const NATIVE = { nativeWidth: 3456, nativeHeight: 2234 };

test("the scale a picture needs is what its shown size takes of the source, rounded up to the slider's step", () => {
  const cases = [
    ["a window smaller than the source", { shownWidth: 1412, shownHeight: 913 }, 450],
    ["a double density screen", { shownWidth: 2824, shownHeight: 1826 }, 850],
    ["a window larger than the source", { shownWidth: 5000, shownHeight: 3000 }, 1000],
    ["a tiny window stays at the slider's minimum", { shownWidth: 20, shownHeight: 10 }, 100],
    ["the taller ratio decides", { shownWidth: 400, shownHeight: 1200 }, 550],
    ["an exact step is not rounded past itself", { shownWidth: 1728, shownHeight: 1117 }, 500],
  ];
  for (const [name, shown, expected] of cases) {
    assert.equal(fitScale({ ...NATIVE, ...shown }), expected, name);
  }
});

test("a fit needs both sizes to be known", () => {
  const shown = { shownWidth: 1412, shownHeight: 913 };
  const bad = [undefined, null, 0, -1, NaN, Infinity];
  for (const value of bad) {
    assert.equal(fitScale({ ...shown, nativeWidth: value, nativeHeight: 2234 }), 1000);
    assert.equal(fitScale({ ...shown, nativeWidth: 3456, nativeHeight: value }), 1000);
    assert.equal(fitScale({ ...NATIVE, shownWidth: value, shownHeight: 913 }), 1000);
    assert.equal(fitScale({ ...NATIVE, shownWidth: 1412, shownHeight: value }), 1000);
  }
});

function started() {
  const made = harness();
  made.controller.capability(true);
  return { ...made, scaleSent: () => made.sent.at(-1).settings.scale_permille };
}

test("in Automatic the request carries the smaller of the person's scale and the fit, and the panel keeps the person's", () => {
  const { controller, sent, scheduled, runLast, scaleSent } = started();
  assert.equal(controller.fit(450), true);
  runLast();
  assert.equal(scaleSent(), 450);
  assert.equal(controller.requested().scale_permille, 1000);
  controller.change({ scale_permille: 300 });
  runLast();
  assert.equal(scaleSent(), 300);
  const count = sent.length;
  assert.equal(controller.fit(600), false, "a fit above the person's scale changes nothing sent");
  assert.equal(scheduled.length, 0);
  assert.equal(sent.length, count);
  assert.equal(controller.fit(200), true);
  runLast();
  assert.equal(scaleSent(), 200);
  assert.equal(controller.requested().scale_permille, 300);
});

test("Manual sends the person's scale whatever the fit, and the switch resends the one that applies", () => {
  const { controller, scheduled, runLast, scaleSent } = started();
  controller.fit(450);
  runLast();
  controller.change({ manual: true, scale_permille: 800 });
  runLast();
  assert.equal(scaleSent(), 800);
  assert.equal(controller.fit(300), false, "a fit is only stored in Manual");
  assert.equal(scheduled.length, 0);
  controller.change({ manual: false });
  runLast();
  assert.equal(scaleSent(), 300);
  controller.change({ manual: true });
  runLast();
  assert.equal(scaleSent(), 800);
});

test("a window being dragged sends once it settles, and the first fit goes at once", () => {
  const { controller, sent, scheduled, runLast } = started();
  controller.fit(900);
  controller.fit(800);
  controller.fit(700);
  assert.equal(scheduled.length, 1);
  runLast();
  assert.equal(sent.length, 2);
  assert.equal(sent[1].settings.scale_permille, 700);
  assert.equal(controller.fit(450, true), true);
  assert.equal(sent.length, 3, "sent without waiting for the delay");
  assert.equal(sent[2].settings.scale_permille, 450);
  assert.equal(scheduled.length, 0);
  assert.equal(controller.pending(), true);
});

test("a new session's first request carries the fit kept from the last", () => {
  const { controller, sent, runLast } = started();
  controller.fit(450);
  runLast();
  controller.disconnect();
  controller.reconnect();
  assert.equal(controller.fit(450), false, "nothing can be sent before the host offers quality");
  const before = sent.length;
  controller.capability(true);
  assert.equal(sent.length, before + 1);
  assert.equal(sent.at(-1).settings.scale_permille, 450, "the first request of the new session already carries it");
});

const repeat = (count, value) => new Array(count).fill(value);

test("the display's rate is the lower quartile of the animation frame intervals, snapped to a common rate where close", () => {
  const jittered = [...repeat(30, 16.7), ...repeat(5, 15), ...repeat(5, 18.5), ...repeat(3, 33.4)];
  const cases = [
    ["60 Hz", repeat(40, 16.67), 60],
    ["120 Hz", repeat(40, 8.33), 120],
    ["144 Hz", repeat(40, 6.94), 144],
    ["jitter and a few dropped frames", jittered, 60],
    ["a busy page that missed most of its frames", [...repeat(16, 16.7), ...repeat(14, 33.3), ...repeat(10, 50)], 60],
    ["50 Hz", repeat(40, 20), 50],
    ["72 Hz", repeat(40, 13.9), 72],
    ["a rate near no common one is rounded", repeat(40, 9.2), 109],
    ["a throttled page says nothing", repeat(40, 100), 0],
    ["a rate above the wire's limit is held to it", repeat(40, 3), 240],
  ];
  for (const [name, deltas, expected] of cases) {
    assert.equal(displayRate(deltas), expected, name);
  }
});

test("too few usable intervals tell nothing, and junk is not counted", () => {
  assert.equal(displayRate(repeat(19, 16.67)), 0);
  assert.equal(displayRate([...repeat(15, 16.67), NaN, Infinity, 0, -4, null, undefined, "16"]), 0);
  assert.equal(displayRate([...repeat(25, 16.67), NaN, Infinity, 0, -4, null, undefined, "16"]), 60);
});

test("in Automatic the page's frame limit is its display's rate, or the smaller of that and the person's cap", () => {
  const { controller, scheduled, runLast, sent } = started();
  assert.equal(sent[0].settings.max_fps, 0, "no cap until the display's rate is known");
  assert.equal(controller.rate(60), true);
  runLast();
  assert.equal(sent.at(-1).settings.max_fps, 60);
  assert.equal(controller.requested().max_fps, 0, "the panel keeps the person's own cap");
  controller.change({ max_fps: 30 });
  runLast();
  assert.equal(sent.at(-1).settings.max_fps, 30);
  assert.equal(controller.rate(120), false, "a rate above the person's cap changes nothing sent");
  assert.equal(scheduled.length, 0);
  controller.change({ max_fps: 144 });
  runLast();
  assert.equal(sent.at(-1).settings.max_fps, 120);
  assert.equal(controller.rate(0), true, "a rate that cannot be told leaves the person's cap");
  runLast();
  assert.equal(sent.at(-1).settings.max_fps, 144);
});

test("Manual keeps the person's frame limit whatever the display, and the switch resends the one that applies", () => {
  const { controller, scheduled, runLast, sent } = started();
  controller.change({ manual: true });
  runLast();
  assert.equal(controller.rate(60), false);
  assert.equal(scheduled.length, 0);
  assert.equal(sent.at(-1).settings.max_fps, 0);
  controller.change({ manual: false });
  runLast();
  assert.equal(sent.at(-1).settings.max_fps, 60);
});

test("a display measured again while the window changes sends once, and a new session keeps the rate", () => {
  const { controller, scheduled, runLast, sent } = started();
  controller.rate(90);
  controller.rate(120);
  controller.rate(60);
  assert.equal(scheduled.length, 1);
  runLast();
  assert.equal(sent.length, 2);
  assert.equal(sent[1].settings.max_fps, 60);
  controller.disconnect();
  controller.reconnect();
  controller.capability(true);
  assert.equal(sent.at(-1).settings.max_fps, 60, "the first request of the new session already carries it");
});

test("background resize debounce does not drop host QualityState updates, and capAutoFps caps Automatic only", () => {
  const { controller, sent, runLast } = started();
  controller.receive({ serial: 1, width: 1920, height: 1080, fps: 60, bitrate_kbps: 8000 });
  controller.fit(700);
  controller.receive({ serial: 1, width: 1600, height: 900, fps: 60, bitrate_kbps: 5000 });
  assert.equal(controller.effective().width, 1600, "host-initiated update is kept while resize debounce waits");
  runLast();
  controller.receive({ serial: 2, width: 1400, height: 800, fps: 60, bitrate_kbps: 5000 });

  controller.capAutoFps(60);
  runLast();
  assert.equal(sent.at(-1).settings.max_fps, 60, "autoFpsCap applies immediately even while display refresh is still 0");
  controller.rate(50);
  runLast();
  assert.equal(sent.at(-1).settings.max_fps, 50, "a slower display rate still caps below autoFpsCap");
  controller.rate(120);
  runLast();
  assert.equal(sent.at(-1).settings.max_fps, 60, "120 Hz display capped to 60 fps on proxied TCP");
  controller.capAutoFps(0);
  runLast();
  assert.equal(sent.at(-1).settings.max_fps, 120, "lifting the cap unlocks full display rate");
  controller.capAutoFps(60);
  runLast();
  controller.change({ manual: true, max_fps: 120 });
  runLast();
  assert.equal(sent.at(-1).settings.max_fps, 120, "Manual mode ignores capAutoFps");
});
