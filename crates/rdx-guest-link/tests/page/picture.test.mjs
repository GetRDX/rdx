import assert from "node:assert/strict";
import { test } from "node:test";

import { createPictureRenderer } from "../../page/picture.js";

function makeGl(overrides = {}) {
  const calls = {
    uploads: 0,
    sharpness: [],
    modes: [],
    dstPixels: [],
    viewports: [],
    minFilters: [],
    magFilters: [],
    mipmaps: 0,
    draws: 0,
    lost: 0,
    shaders: [],
  };
  const locs = {
    dstPixel: { name: "dstPixel" },
    mode: { name: "mode" },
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
    createShader: (kind) => ({ kind }),
    shaderSource(shaderObj, source) {
      calls.shaders.push({ kind: shaderObj?.kind, source });
    },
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
    },
    uniform1f: (loc, value) => { if (loc === locs.sharpness) calls.sharpness.push(value); },
    drawArrays: () => { calls.draws += 1; },
    getExtension: () => ({ loseContext: () => { calls.lost += 1; } }),
    ...overrides,
  };
  return { gl, calls };
}

test("WebGL2 renders to physical display size with 1:1 nearest, bilinear bicubic scaling, direct downsampling below 0.5x without mipmaps, RCAS in sharp, preserveDrawingBuffer:false, and static redraw()", () => {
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

  renderer.redraw("sharp", 1689, 950);
  assert.equal(calls.draws, 0);

  const image = {};
  renderer.draw(image, 1920, 1080, "auto");
  assert.deepEqual(calls.viewports.at(-1), [0, 0, 1920, 1080]);
  assert.equal(calls.modes.at(-1), 0, "exact 1:1 uses NEAREST mode");
  assert.equal(calls.minFilters.at(-1), gl.NEAREST);
  assert.equal(calls.magFilters.at(-1), gl.NEAREST);
  assert.equal(calls.sharpness.at(-1), 0);
  assert.equal(widthWrites, 1);

  renderer.draw(image, 2560, 1440, "auto", 1689, 950);
  assert.deepEqual(calls.viewports.at(-1), [0, 0, 1689, 950]);
  assert.equal(canvas.width, 1689);
  assert.equal(canvas.height, 950);
  assert.equal(calls.modes.at(-1), 2, "auto downscale >= 0.5 uses bicubic mode");
  assert.equal(calls.mipmaps, 0, "zero mipmap generation");
  assert.equal(calls.sharpness.at(-1), 0);

  const uploadsBeforeRedraw = calls.uploads;
  renderer.redraw("sharp", 1689, 950);
  assert.equal(calls.uploads, uploadsBeforeRedraw, "redraw reuses retained WebGL texture without re-upload");
  assert.equal(calls.modes.at(-1), 2, "sharp downscale uses bicubic + RCAS");
  assert.ok(calls.sharpness.at(-1) > 0, "sharp mode enables clamped luma RCAS");
  assert.equal(widthWrites, 2, "same dst size does not reallocate canvas buffer");

  renderer.redraw("auto", 800, 450);
  assert.deepEqual(calls.viewports.at(-1), [0, 0, 800, 450]);
  assert.equal(calls.modes.at(-1), 3, "ratio < 0.5 selects direct multi-tap downsample mode");
  assert.equal(calls.mipmaps, 0, "steep downscale never calls generateMipmap");
  assert.equal(calls.minFilters.at(-1), gl.LINEAR);
  assert.equal(calls.magFilters.at(-1), gl.LINEAR);
  renderer.redraw("sharp", 800, 450);
  assert.equal(calls.modes.at(-1), 3, "sharp steep downscale uses downsample + RCAS");
  assert.ok(calls.sharpness.at(-1) > 0);
  renderer.redraw("bilinear", 800, 450);
  assert.equal(calls.modes.at(-1), 1, "bilinear mode selects bilinear shader path");
  assert.equal(calls.mipmaps, 0, "bilinear steep downscale never calls generateMipmap");

  renderer.draw(image, 1280, 720, "auto", 1920, 1080);
  assert.deepEqual(calls.viewports.at(-1), [0, 0, 1920, 1080]);
  assert.equal(calls.modes.at(-1), 2, "auto upscale uses bicubic mode");
  assert.equal(calls.mipmaps, 0);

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

test("fragment shader uses bilinear Catmull-Rom bicubic and direct multi-tap downsampling without sin() or generateMipmap", () => {
  const { gl, calls } = makeGl();
  const canvas = {
    width: 2,
    height: 2,
    getContext: (kind) => (kind === "webgl2" ? gl : null),
  };
  const renderer = createPictureRenderer(canvas);
  const frag = calls.shaders.find((entry) => entry.kind === gl.FRAGMENT_SHADER)?.source ?? "";
  assert.ok(frag.includes("sampleBicubic"), "fragment shader includes Catmull-Rom bicubic sampler");
  assert.ok(frag.includes("sampleDownsample"), "fragment shader includes direct multi-tap downsampler");
  assert.equal(/\bsin\s*\(/.test(frag), false, "fragment shader eliminates per-tap sin() calls");
  assert.equal(frag.includes("lanczos2"), false, "fragment shader removes single-pass Lanczos2");
  assert.equal(frag.includes("mipLevel"), false, "fragment shader removes mipLevel uniform");

  for (let i = 0; i < 5; i += 1) {
    renderer.draw({}, 3840, 2160, "auto", 640, 360);
  }
  assert.equal(calls.mipmaps, 0, "repeated steep-downscale frames never generate mipmaps");
  assert.equal(calls.modes.at(-1), 3, "steep downscale below 0.25x uses direct downsample mode");
  assert.equal(calls.minFilters.at(-1), gl.LINEAR);

  renderer.draw({}, 3840, 2160, "sharp", 1920, 1080);
  assert.equal(calls.modes.at(-1), 2, "exact 0.5x downscale uses bicubic mode");
  assert.ok(calls.sharpness.at(-1) > 0, "sharp mode enables RCAS on bicubic pass");
});

function makeWebGpu({ maxTextureDimension2D = 8192, hasImportExternalTexture = true } = {}) {
  let resolveLost;
  const lost = new Promise((resolve) => {
    resolveLost = resolve;
  });
  const calls = {
    configured: [],
    unconfigured: 0,
    shaders: [],
    imports: [],
    copies: [],
    uniformWrites: [],
    draws: [],
    submits: 0,
    destroyed: 0,
  };
  const device = {
    limits: { maxTextureDimension2D },
    lost,
    createSampler: (desc) => ({ kind: "sampler", desc }),
    createBuffer: (desc) => ({ kind: "buffer", desc, destroy() {} }),
    createTexture: (desc) => ({
      kind: "texture",
      desc,
      createView: () => ({ kind: "texture-view" }),
      destroy() {},
    }),
    createShaderModule: ({ code }) => {
      calls.shaders.push(code);
      return { kind: "shader", code };
    },
    createRenderPipeline: (desc) => ({
      kind: "pipeline",
      desc,
      getBindGroupLayout: (index) => ({ kind: "bgl", index }),
    }),
    createBindGroup: (desc) => ({ kind: "bind-group", desc }),
    createCommandEncoder: () => ({
      beginRenderPass: () => ({
        setPipeline() {},
        setBindGroup() {},
        draw: (count) => calls.draws.push(count),
        end() {},
      }),
      finish: () => ({ kind: "cmd" }),
    }),
    queue: {
      writeBuffer: (_buf, _offset, data) => {
        const copy = data.slice(0);
        const f32 = new Float32Array(copy);
        const u32 = new Uint32Array(copy);
        calls.uniformWrites.push({
          dstPixel: [f32[0], f32[1]],
          texSize: [f32[2], f32[3]],
          mode: u32[4],
          sharpness: f32[5],
        });
      },
      copyExternalImageToTexture: (src, dst, size) => {
        calls.copies.push({ source: src.source, size });
      },
      submit: (cmds) => {
        calls.submits += cmds.length;
      },
    },
    destroy: () => {
      calls.destroyed += 1;
    },
  };
  if (hasImportExternalTexture) {
    device.importExternalTexture = ({ source }) => {
      calls.imports.push(source);
      return { kind: "external-texture", source };
    };
  }
  const gpuContext = {
    configure: (opts) => calls.configured.push(opts),
    unconfigure: () => {
      calls.unconfigured += 1;
    },
    getCurrentTexture: () => ({
      createView: () => ({ kind: "swapchain-view" }),
    }),
  };
  const gpu = {
    getPreferredCanvasFormat: () => "bgra8unorm",
    requestAdapter: async () => ({
      requestDevice: async () => device,
    }),
  };
  return { gpu, device, gpuContext, calls, triggerLost: (info = { reason: "unknown" }) => resolveLost(info) };
}

test("WebGPU selects importExternalTexture zero-copy VideoFrame path with WGSL filter modes and RCAS sharp mode", async () => {
  const { gpu, gpuContext, calls } = makeWebGpu({ maxTextureDimension2D: 4096 });
  const { gl, calls: glCalls } = makeGl();
  const contextsRequested = [];
  const canvas = {
    width: 2,
    height: 2,
    getContext(kind) {
      contextsRequested.push(kind);
      if (kind === "webgpu") return gpuContext;
      if (kind === "webgl2") return gl;
      return null;
    },
  };

  const renderer = createPictureRenderer(canvas, { gpu });
  await renderer.ready;

  assert.equal(renderer.backend, "webgpu");
  assert.equal(renderer.supportsSharp, true);
  assert.deepEqual(contextsRequested, ["webgpu"]);
  assert.equal(calls.configured.length, 1);
  assert.equal(calls.configured[0].alphaMode, "opaque");
  assert.equal(calls.shaders.length, 1);
  assert.ok(calls.shaders[0].includes("texture_external"));
  assert.ok(calls.shaders[0].includes("textureSampleBaseClampToEdge"));
  assert.ok(calls.shaders[0].includes("sample_bicubic"));
  assert.ok(calls.shaders[0].includes("sample_downsample"));
  assert.ok(calls.shaders[0].includes("apply_rcas"));

  const videoFrame = { codedWidth: 1920, codedHeight: 1080 };
  renderer.draw(videoFrame, 1920, 1080, "auto");
  assert.equal(calls.imports.length, 1);
  assert.equal(calls.imports[0], videoFrame);
  assert.equal(calls.uniformWrites.at(-1).mode, 0);
  assert.equal(calls.uniformWrites.at(-1).sharpness, 0);
  assert.equal(glCalls.uploads, 0);
  assert.equal(glCalls.draws, 0);

  renderer.draw(videoFrame, 2560, 1440, "auto", 1689, 950);
  assert.equal(canvas.width, 1689);
  assert.equal(canvas.height, 950);
  assert.equal(calls.uniformWrites.at(-1).mode, 2);
  assert.equal(calls.uniformWrites.at(-1).sharpness, 0);

  renderer.draw(videoFrame, 2560, 1440, "sharp", 1689, 950);
  assert.equal(calls.uniformWrites.at(-1).mode, 2);
  assert.ok(calls.uniformWrites.at(-1).sharpness > 0);

  renderer.draw(videoFrame, 2560, 1440, "bilinear", 1689, 950);
  assert.equal(calls.uniformWrites.at(-1).mode, 1);
  assert.equal(calls.uniformWrites.at(-1).sharpness, 0);

  renderer.draw(videoFrame, 3840, 2160, "auto", 800, 450);
  assert.equal(calls.uniformWrites.at(-1).mode, 3);
  assert.equal(calls.uniformWrites.at(-1).sharpness, 0);

  renderer.draw(videoFrame, 3840, 2160, "sharp", 8192, 4608);
  assert.equal(canvas.width, 4096);
  assert.equal(canvas.height, 2304);
  assert.ok(calls.uniformWrites.at(-1).sharpness > 0);
  assert.equal(calls.draws.length, 6);
  assert.equal(calls.submits, 6);
});

test("WebGPU falls back cleanly to WebGL2 without locking canvas when adapter is missing or importExternalTexture is absent", async () => {
  for (const gpu of [
    { requestAdapter: async () => null },
    makeWebGpu({ hasImportExternalTexture: false }).gpu,
  ]) {
    const { gl, calls: glCalls } = makeGl();
    const contextsRequested = [];
    const fallbacks = [];
    const canvas = {
      width: 2,
      height: 2,
      getContext(kind) {
        contextsRequested.push(kind);
        return kind === "webgl2" ? gl : null;
      },
    };

    const renderer = createPictureRenderer(canvas, {
      gpu,
      onFallback: (event) => fallbacks.push(event),
    });
    await renderer.ready;

    assert.equal(renderer.backend, "webgl2");
    assert.equal(renderer.supportsSharp, true);
    assert.deepEqual(contextsRequested, ["webgl2"]);
    assert.equal(fallbacks.length, 1);
    assert.equal(fallbacks[0].backend, "webgl2");

    renderer.draw({}, 1920, 1080, "sharp", 1280, 720);
    assert.equal(glCalls.uploads, 1);
    assert.equal(glCalls.draws, 1);
    assert.ok(glCalls.sharpness.at(-1) > 0);
  }
});

test("WebGPU device.lost falls back cleanly to WebGL2 without dropping the session", async () => {
  const { gpu, gpuContext, calls, triggerLost } = makeWebGpu();
  const { gl, calls: glCalls } = makeGl();
  const fallbacks = [];
  const canvas = {
    width: 2,
    height: 2,
    getContext(kind) {
      if (kind === "webgpu") return gpuContext;
      if (kind === "webgl2") return gl;
      return null;
    },
  };

  const renderer = createPictureRenderer(canvas, {
    gpu,
    onFallback: (event) => fallbacks.push(event),
  });
  await renderer.ready;
  assert.equal(renderer.backend, "webgpu");

  renderer.draw({ codedWidth: 1280, codedHeight: 720 }, 1280, 720, "auto");
  assert.equal(calls.imports.length, 1);
  assert.equal(glCalls.draws, 0);

  triggerLost({ reason: "unknown" });
  await Promise.resolve();
  await Promise.resolve();

  assert.equal(calls.unconfigured, 1);
  assert.equal(renderer.backend, "webgl2");
  assert.equal(renderer.supportsSharp, true);
  assert.equal(fallbacks.at(-1)?.reason, "device-lost");

  renderer.draw({}, 1280, 720, "sharp", 1920, 1080);
  assert.equal(glCalls.uploads, 1);
  assert.equal(glCalls.draws, 1);
  assert.equal(calls.imports.length, 1);
});

test("WebGPU uses copyExternalImageToTexture for ImageBitmap frames and supports static redraw()", async () => {
  const prevImageBitmap = globalThis.ImageBitmap;
  class FakeImageBitmap {}
  globalThis.ImageBitmap = FakeImageBitmap;
  try {
    const { gpu, gpuContext, calls } = makeWebGpu();
    const canvas = {
      width: 2,
      height: 2,
      getContext: (kind) => (kind === "webgpu" ? gpuContext : null),
    };
    const renderer = createPictureRenderer(canvas, { gpu });
    await renderer.ready;

    const bitmap = new FakeImageBitmap();
    renderer.draw(bitmap, 1280, 720, "auto", 1920, 1080);
    assert.equal(calls.imports.length, 0);
    assert.equal(calls.copies.length, 1);
    assert.equal(calls.copies[0].source, bitmap);
    assert.equal(calls.draws.length, 1);

    renderer.redraw("sharp", 1920, 1080);
    assert.equal(calls.copies.length, 1);
    assert.equal(calls.draws.length, 2);
    assert.ok(calls.uniformWrites.at(-1).sharpness > 0);
  } finally {
    globalThis.ImageBitmap = prevImageBitmap;
  }
});


