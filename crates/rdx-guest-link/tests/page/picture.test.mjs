import assert from "node:assert/strict";
import { test } from "node:test";

import { createPictureRenderer } from "../../page/picture.js";

function makeGl(overrides = {}) {
  const calls = {
    uploads: 0,
    sharpness: [],
    modes: [],
    mipLevels: [],
    dstPixels: [],
    viewports: [],
    minFilters: [],
    magFilters: [],
    mipmaps: 0,
    draws: 0,
    lost: 0,
  };
  const locs = {
    dstPixel: { name: "dstPixel" },
    mode: { name: "mode" },
    mipLevel: { name: "mipLevel" },
    sharpness: { name: "sharpness" },
  };
  const gl = {
    VERTEX_SHADER: 1,
    FRAGMENT_SHADER: 2,
    COMPILE_STATUS: 3,
    LINK_STATUS: 4,
    ARRAY_BUFFER: 5,
    STATIC_DRAW: 6,
    FLOAT: 7,
    TEXTURE_2D: 8,
    TEXTURE_WRAP_S: 9,
    TEXTURE_WRAP_T: 10,
    CLAMP_TO_EDGE: 11,
    TEXTURE_MIN_FILTER: 12,
    TEXTURE_MAG_FILTER: 13,
    LINEAR: 14,
    NEAREST: 19,
    LINEAR_MIPMAP_LINEAR: 20,
    MAX_TEXTURE_SIZE: 21,
    UNPACK_FLIP_Y_WEBGL: 15,
    RGBA: 16,
    UNSIGNED_BYTE: 17,
    TRIANGLE_STRIP: 18,
    createProgram: () => ({}),
    createShader: () => ({}),
    shaderSource() {},
    compileShader() {},
    getShaderParameter: () => true,
    getShaderInfoLog: () => "",
    attachShader() {},
    linkProgram() {},
    getProgramParameter: () => true,
    getProgramInfoLog: () => "",
    useProgram() {},
    createBuffer: () => ({}),
    bindBuffer() {},
    bufferData() {},
    getAttribLocation: () => 0,
    enableVertexAttribArray() {},
    vertexAttribPointer() {},
    createTexture: () => ({}),
    bindTexture() {},
    texParameteri(_target, pname, param) {
      if (pname === gl.TEXTURE_MIN_FILTER) calls.minFilters.push(param);
      if (pname === gl.TEXTURE_MAG_FILTER) calls.magFilters.push(param);
    },
    pixelStorei() {},
    getParameter: (pname) => (pname === gl.MAX_TEXTURE_SIZE ? 16384 : 0),
    getUniformLocation: (_program, name) => locs[name] ?? { name },
    viewport: (...args) => calls.viewports.push(args),
    texImage2D: () => { calls.uploads += 1; },
    generateMipmap: () => { calls.mipmaps += 1; },
    uniform2f: (loc, x, y) => { if (loc === locs.dstPixel) calls.dstPixels.push([x, y]); },
    uniform1i: (loc, value) => {
      if (loc === locs.mode) calls.modes.push(value);
      if (loc === locs.mipLevel) calls.mipLevels.push(value);
    },
    uniform1f: (loc, value) => { if (loc === locs.sharpness) calls.sharpness.push(value); },
    drawArrays: () => { calls.draws += 1; },
    getExtension: () => ({ loseContext: () => { calls.lost += 1; } }),
    ...overrides,
  };
  return { gl, calls };
}

test("WebGL2 renders to physical display size with 1:1 nearest, Lanczos2 scaling, mipmaps below 0.5x, RCAS in sharp, preserveDrawingBuffer:false, and static redraw()", () => {
  const { gl, calls } = makeGl({
    getParameter: (pname) => (pname === 21 ? 4096 : 0),
  });
  const contextsRequested = [];
  const contextOptions = [];
  let widthWrites = 0;
  let heightWrites = 0;
  let w = 2;
  let h = 2;
  const canvas = {
    get width() { return w; },
    set width(value) { w = value; widthWrites += 1; },
    get height() { return h; },
    set height(value) { h = value; heightWrites += 1; },
    getContext(kind, opts) {
      contextsRequested.push(kind);
      contextOptions.push(opts);
      return kind === "webgl2" ? gl : null;
    },
  };

  const renderer = createPictureRenderer(canvas);
  assert.equal(renderer.supportsSharp, true);
  assert.deepEqual(contextsRequested, ["webgl2"], "never creates a 2D context when WebGL2 succeeds");
  assert.equal(contextOptions[0]?.preserveDrawingBuffer, false, "allows zero-copy swapchain flip / DirectComposition overlay");
  assert.equal(contextOptions[0]?.powerPreference, "high-performance", "prefers discrete/high-performance GPU");
  assert.equal(contextOptions[0]?.desynchronized, undefined, "never enables desynchronized (prevents black flicker)");

  // Calling redraw() before any frame has been uploaded is a safe no-op.
  renderer.redraw("sharp", 1689, 950);
  assert.equal(calls.draws, 0);

  const image = {};
  // 1. Exact 1:1 (fallback to source size when display dims omitted): NEAREST passthrough.
  renderer.draw(image, 1920, 1080, "auto");
  assert.deepEqual(calls.viewports.at(-1), [0, 0, 1920, 1080]);
  assert.equal(calls.modes.at(-1), 0, "exact 1:1 uses NEAREST mode");
  assert.equal(calls.minFilters.at(-1), gl.NEAREST);
  assert.equal(calls.magFilters.at(-1), gl.NEAREST);
  assert.equal(calls.sharpness.at(-1), 0);
  assert.equal(widthWrites, 1);

  // 2. Downscale 2560x1440 -> 1689x950 (ratio 0.66 >= 0.5) in auto: Lanczos2 with no mipmaps.
  renderer.draw(image, 2560, 1440, "auto", 1689, 950);
  assert.deepEqual(calls.viewports.at(-1), [0, 0, 1689, 950]);
  assert.equal(canvas.width, 1689);
  assert.equal(canvas.height, 950);
  assert.equal(calls.modes.at(-1), 2, "auto downscale uses Lanczos2");
  assert.equal(calls.mipLevels.at(-1), 0);
  assert.equal(calls.mipmaps, 0, "ratio >= 0.5 avoids mipmap generation cost");
  assert.equal(calls.sharpness.at(-1), 0);

  // 3. Static desktop redraw on filter switch to sharp: reuses uploaded texture with RCAS enabled.
  const uploadsBeforeRedraw = calls.uploads;
  renderer.redraw("sharp", 1689, 950);
  assert.equal(calls.uploads, uploadsBeforeRedraw, "redraw reuses retained WebGL texture without re-upload");
  assert.equal(calls.modes.at(-1), 2, "sharp downscale uses Lanczos2 + RCAS");
  assert.ok(calls.sharpness.at(-1) > 0, "sharp mode enables clamped luma RCAS");
  assert.equal(widthWrites, 2, "same dst size does not reallocate canvas buffer");

  // 4. Steep downscale 2560x1440 -> 800x450 (ratio 0.3125 < 0.5) via redraw: pre-filters with mipmap once.
  renderer.redraw("auto", 800, 450);
  assert.deepEqual(calls.viewports.at(-1), [0, 0, 800, 450]);
  assert.equal(calls.modes.at(-1), 2);
  assert.equal(calls.mipLevels.at(-1), 1, "ratio < 0.5 selects mip level 1");
  assert.equal(calls.mipmaps, 1);
  assert.equal(calls.minFilters.at(-1), gl.LINEAR_MIPMAP_LINEAR);
  renderer.redraw("bilinear", 800, 450);
  assert.equal(calls.modes.at(-1), 1, "bilinear mode selects bilinear shader path");
  assert.equal(calls.mipmaps, 1, "reuses already-generated mipmaps for the same frame");

  // 5. Upscale 1280x720 -> 1920x1080 in auto: Lanczos2 with no mipmaps.
  renderer.draw(image, 1280, 720, "auto", 1920, 1080);
  assert.deepEqual(calls.viewports.at(-1), [0, 0, 1920, 1080]);
  assert.equal(calls.modes.at(-1), 2, "auto upscale uses Lanczos2");
  assert.equal(calls.mipLevels.at(-1), 0);

  // 6. Clamps oversized display dimensions to MAX_TEXTURE_SIZE (4096) preserving aspect ratio.
  renderer.redraw("auto", 8192, 4608);
  assert.deepEqual(calls.viewports.at(-1), [0, 0, 4096, 2304]);
  assert.equal(canvas.width, 4096);
  assert.equal(canvas.height, 2304);
  assert.equal(heightWrites, 5);
});

test("WebGL2 renderer uses texSubImage2D on matching-dimension frames and reallocates only on resize", () => {
  let subUploads = 0;
  const { gl, calls } = makeGl({
    texSubImage2D: () => {
      subUploads += 1;
    },
  });
  const canvas = {
    width: 2,
    height: 2,
    getContext: (kind) => (kind === "webgl2" ? gl : null),
  };
  const renderer = createPictureRenderer(canvas);
  const image = {};
  renderer.draw(image, 1920, 1080, "bilinear");
  renderer.draw(image, 1920, 1080, "bilinear");
  renderer.draw(image, 1920, 1080, "sharp");
  assert.equal(calls.uploads, 1, "texImage2D allocates texture storage once");
  assert.equal(subUploads, 2, "matching-dimension frames update in place with texSubImage2D");

  renderer.draw(image, 1280, 720, "bilinear");
  renderer.draw(image, 1280, 720, "bilinear");
  assert.equal(calls.uploads, 2, "dimension change reallocates once");
  assert.equal(subUploads, 3, "subsequent frames at new dimension resume texSubImage2D");
});

test("falls back to a 2D context only when WebGL2 is unavailable or not a WebGL2 context", () => {
  for (const stub of [null, { drawImage() {} }]) {
    const drawn = [];
    const context = { drawImage: (...args) => drawn.push(args) };
    const canvas = {
      width: 2,
      height: 2,
      getContext: (kind) => (kind === "webgl2" ? stub : kind === "2d" ? context : null),
    };

    const renderer = createPictureRenderer(canvas);
    const image = {};
    assert.equal(renderer.supportsSharp, false);
    renderer.draw(image, 1920, 1080, "sharp");
    assert.equal(canvas.width, 1920);
    assert.equal(canvas.height, 1080);
    assert.deepEqual(drawn, [[image, 0, 0, 1920, 1080]]);
  }
});

test("a failed WebGL2 shader loses its context and never requests 2D on the locked canvas", () => {
  const { gl, calls } = makeGl({
    getShaderParameter: () => false,
    getShaderInfoLog: () => "shader refused",
  });
  const contextsRequested = [];
  const canvas = {
    getContext(kind) {
      contextsRequested.push(kind);
      return kind === "webgl2" ? gl : null;
    },
  };

  assert.throws(
    () => createPictureRenderer(canvas),
    (err) => err instanceof Error && err.message === "webgl shader failed" && !err.message.includes("shader refused"),
  );
  assert.equal(calls.lost, 1);
  assert.deepEqual(contextsRequested, ["webgl2"]);
});

test("webglcontextlost pauses draws and webglcontextrestored reinitializes and resumes", () => {
  const { gl, calls } = makeGl();
  let programs = 0;
  gl.createProgram = () => {
    programs += 1;
    return {};
  };
  const listeners = {};
  const canvas = {
    width: 2,
    height: 2,
    getContext: (kind) => (kind === "webgl2" ? gl : null),
    addEventListener: (type, fn) => {
      (listeners[type] ??= []).push(fn);
    },
  };

  const renderer = createPictureRenderer(canvas);
  assert.equal(programs, 1);
  renderer.draw({}, 1920, 1080, "bilinear");
  assert.equal(calls.draws, 1);

  let prevented = false;
  listeners.webglcontextlost[0]({ preventDefault: () => { prevented = true; } });
  assert.equal(prevented, true);
  renderer.draw({}, 1920, 1080, "bilinear");
  assert.equal(calls.draws, 1, "no draws while context is lost");

  listeners.webglcontextrestored[0]();
  assert.equal(programs, 2, "GL pipeline rebuilt on restore");
  renderer.draw({}, 1920, 1080, "bilinear");
  assert.equal(calls.draws, 2, "drawing resumes after restore");
});

test("WebGL2 gracefully retries base options if a browser rejects powerPreference", () => {
  const { gl, calls } = makeGl();
  const seenOptions = [];
  const canvas = {
    width: 2,
    height: 2,
    getContext(kind, opts) {
      if (kind !== "webgl2") return null;
      seenOptions.push(opts);
      if (opts?.powerPreference) return null;
      return gl;
    },
  };
  const renderer = createPictureRenderer(canvas);
  assert.equal(renderer.supportsSharp, true);
  assert.equal(seenOptions.length, 2);
  assert.equal(seenOptions[0].powerPreference, "high-performance");
  assert.equal(seenOptions[1].powerPreference, undefined);
  assert.equal(seenOptions[1].preserveDrawingBuffer, false);
  assert.equal(seenOptions[1].desynchronized, undefined);
  renderer.draw({}, 1280, 720, "auto");
  assert.equal(calls.draws, 1);
});

test("createPictureRenderer throws eagerly when neither WebGL2 nor 2D context is available", () => {
  const canvas = { getContext: () => null };
  assert.throws(() => createPictureRenderer(canvas), /2d canvas context unavailable/);
});
