const VERTEX = `#version 300 es
in vec2 position;
out vec2 uv;
void main() {
  uv = vec2((position.x + 1.0) * 0.5, (1.0 - position.y) * 0.5);
  gl_Position = vec4(position, 0.0, 1.0);
}`;

const FRAGMENT = `#version 300 es
precision highp float;
precision highp int;
uniform sampler2D picture;
uniform vec2 dstPixel;
uniform int mode;
uniform float sharpness;
in vec2 uv;
out vec4 fragColor;

vec3 fetchTexel(ivec2 coord, ivec2 maxCoord) {
  return texelFetch(picture, clamp(coord, ivec2(0), maxCoord), 0).rgb;
}

vec3 sampleBicubic(vec2 coordUv) {
  vec2 texSize = vec2(textureSize(picture, 0));
  vec2 invSize = 1.0 / texSize;
  vec2 p = coordUv * texSize;
  vec2 tc = floor(p - 0.5) + 0.5;
  vec2 f = p - tc;
  vec2 f2 = f * f;
  vec2 f3 = f2 * f;

  vec2 w0 = f2 - 0.5 * (f3 + f);
  vec2 w1 = 1.5 * f3 - 2.5 * f2 + 1.0;
  vec2 w3 = 0.5 * (f3 - f2);
  vec2 w2 = 1.0 - w0 - w1 - w3;

  vec2 w12 = w1 + w2;
  vec2 t0 = (tc - 1.0) * invSize;
  vec2 t12 = (tc + w2 / w12) * invSize;
  vec2 t3 = (tc + 2.0) * invSize;

  vec3 c00 = texture(picture, vec2(t0.x, t0.y)).rgb;
  vec3 c10 = texture(picture, vec2(t12.x, t0.y)).rgb;
  vec3 c20 = texture(picture, vec2(t3.x, t0.y)).rgb;

  vec3 c01 = texture(picture, vec2(t0.x, t12.y)).rgb;
  vec3 c11 = texture(picture, vec2(t12.x, t12.y)).rgb;
  vec3 c21 = texture(picture, vec2(t3.x, t12.y)).rgb;

  vec3 c02 = texture(picture, vec2(t0.x, t3.y)).rgb;
  vec3 c12 = texture(picture, vec2(t12.x, t3.y)).rgb;
  vec3 c22 = texture(picture, vec2(t3.x, t3.y)).rgb;

  vec3 r0 = c00 * w0.x + c10 * w12.x + c20 * w3.x;
  vec3 r1 = c01 * w0.x + c11 * w12.x + c21 * w3.x;
  vec3 r2 = c02 * w0.x + c12 * w12.x + c22 * w3.x;
  return clamp(r0 * w0.y + r1 * w12.y + r2 * w3.y, 0.0, 1.0);
}

vec3 sampleDownsample(vec2 coordUv) {
  vec2 texSize = vec2(textureSize(picture, 0));
  vec2 ratio = texSize * dstPixel;
  if (max(ratio.x, ratio.y) > 4.0) {
    vec2 stepUv = dstPixel * (1.0 / 3.0);
    vec3 sum = texture(picture, coordUv + vec2(-stepUv.x, -stepUv.y)).rgb
             + texture(picture, coordUv + vec2(0.0, -stepUv.y)).rgb
             + texture(picture, coordUv + vec2(stepUv.x, -stepUv.y)).rgb
             + texture(picture, coordUv + vec2(-stepUv.x, 0.0)).rgb
             + texture(picture, coordUv).rgb
             + texture(picture, coordUv + vec2(stepUv.x, 0.0)).rgb
             + texture(picture, coordUv + vec2(-stepUv.x, stepUv.y)).rgb
             + texture(picture, coordUv + vec2(0.0, stepUv.y)).rgb
             + texture(picture, coordUv + vec2(stepUv.x, stepUv.y)).rgb;
    return sum * (1.0 / 9.0);
  }
  vec2 off = dstPixel * 0.25;
  vec3 sum = texture(picture, coordUv + vec2(-off.x, -off.y)).rgb
           + texture(picture, coordUv + vec2(off.x, -off.y)).rgb
           + texture(picture, coordUv + vec2(-off.x, off.y)).rgb
           + texture(picture, coordUv + vec2(off.x, off.y)).rgb;
  return sum * 0.25;
}

float luma(vec3 rgb) {
  return dot(rgb, vec3(0.2126, 0.7152, 0.0722));
}

vec3 applyRcas(vec3 e, vec3 b, vec3 d, vec3 f, vec3 h, float strength) {
  float ye = luma(e);
  float yb = luma(b);
  float yd = luma(d);
  float yf = luma(f);
  float yh = luma(h);
  float low = min(min(yb, yd), min(yf, yh));
  float high = max(max(yb, yd), max(yf, yh));
  float hitLow = min(low, ye) / max(4.0 * high, 1.0 / 1024.0);
  float hitHigh = (1.0 - max(high, ye)) / min(4.0 * low - 4.0, -1.0 / 1024.0);
  float lobe = max(-0.1875, min(max(-hitLow, hitHigh), 0.0)) * strength;
  float yOut = clamp((lobe * (yb + yd + yf + yh) + ye) / (4.0 * lobe + 1.0), 0.0, 1.0);
  return clamp(e + (yOut - ye), 0.0, 1.0);
}

void main() {
  vec3 color;
  if (mode == 0) {
    ivec2 texSize = textureSize(picture, 0);
    ivec2 maxCoord = texSize - 1;
    ivec2 at = clamp(ivec2(floor(uv * vec2(texSize))), ivec2(0), maxCoord);
    color = texelFetch(picture, at, 0).rgb;
    if (sharpness > 0.0) {
      vec3 b = fetchTexel(at + ivec2(0, -1), maxCoord);
      vec3 d = fetchTexel(at + ivec2(-1, 0), maxCoord);
      vec3 f = fetchTexel(at + ivec2(1, 0), maxCoord);
      vec3 h = fetchTexel(at + ivec2(0, 1), maxCoord);
      color = applyRcas(color, b, d, f, h, sharpness);
    }
  } else if (mode == 2 || mode == 3) {
    color = mode == 3 ? sampleDownsample(uv) : sampleBicubic(uv);
    if (sharpness > 0.0) {
      vec3 b = texture(picture, uv - vec2(0.0, dstPixel.y)).rgb;
      vec3 d = texture(picture, uv - vec2(dstPixel.x, 0.0)).rgb;
      vec3 f = texture(picture, uv + vec2(dstPixel.x, 0.0)).rgb;
      vec3 h = texture(picture, uv + vec2(0.0, dstPixel.y)).rgb;
      color = applyRcas(color, b, d, f, h, sharpness);
    }
  } else {
    color = texture(picture, uv).rgb;
  }
  fragColor = vec4(color, 1.0);
}`;

const WGSL_COMMON = `
struct VsOut {
  @builtin(position) pos: vec4<f32>,
  @location(0) uv: vec2<f32>,
};

struct Params {
  dst_pixel: vec2<f32>,
  tex_size: vec2<f32>,
  mode: u32,
  sharpness: f32,
  pad0: f32,
  pad1: f32,
};

@group(0) @binding(0) var linear_sampler: sampler;
@group(0) @binding(2) var<uniform> params: Params;

@vertex
fn vs_main(@builtin(vertex_index) idx: u32) -> VsOut {
  var positions = array<vec2<f32>, 4>(
    vec2<f32>(-1.0, -1.0),
    vec2<f32>(1.0, -1.0),
    vec2<f32>(-1.0, 1.0),
    vec2<f32>(1.0, 1.0),
  );
  let p = positions[idx];
  var out: VsOut;
  out.pos = vec4<f32>(p, 0.0, 1.0);
  out.uv = vec2<f32>((p.x + 1.0) * 0.5, (1.0 - p.y) * 0.5);
  return out;
}

fn luma(rgb: vec3<f32>) -> f32 {
  return dot(rgb, vec3<f32>(0.2126, 0.7152, 0.0722));
}

fn apply_rcas(e: vec3<f32>, b: vec3<f32>, d: vec3<f32>, f: vec3<f32>, h: vec3<f32>, strength: f32) -> vec3<f32> {
  let ye = luma(e);
  let yb = luma(b);
  let yd = luma(d);
  let yf = luma(f);
  let yh = luma(h);
  let low = min(min(yb, yd), min(yf, yh));
  let high = max(max(yb, yd), max(yf, yh));
  let hit_low = min(low, ye) / max(4.0 * high, 1.0 / 1024.0);
  let hit_high = (1.0 - max(high, ye)) / min(4.0 * low - 4.0, -1.0 / 1024.0);
  let lobe = max(-0.1875, min(max(-hit_low, hit_high), 0.0)) * strength;
  let y_out = clamp((lobe * (yb + yd + yf + yh) + ye) / (4.0 * lobe + 1.0), 0.0, 1.0);
  return clamp(e + vec3<f32>(y_out - ye), vec3<f32>(0.0), vec3<f32>(1.0));
}

fn sample_bicubic(coord_uv: vec2<f32>) -> vec3<f32> {
  let tex_size = picture_size();
  let inv_size = 1.0 / tex_size;
  let p = coord_uv * tex_size;
  let tc = floor(p - 0.5) + 0.5;
  let f = p - tc;
  let f2 = f * f;
  let f3 = f2 * f;

  let w0 = f2 - 0.5 * (f3 + f);
  let w1 = 1.5 * f3 - 2.5 * f2 + 1.0;
  let w3 = 0.5 * (f3 - f2);
  let w2 = 1.0 - w0 - w1 - w3;

  let w12 = w1 + w2;
  let t0 = (tc - 1.0) * inv_size;
  let t12 = (tc + w2 / w12) * inv_size;
  let t3 = (tc + 2.0) * inv_size;

  let c00 = sample_linear(vec2<f32>(t0.x, t0.y));
  let c10 = sample_linear(vec2<f32>(t12.x, t0.y));
  let c20 = sample_linear(vec2<f32>(t3.x, t0.y));

  let c01 = sample_linear(vec2<f32>(t0.x, t12.y));
  let c11 = sample_linear(vec2<f32>(t12.x, t12.y));
  let c21 = sample_linear(vec2<f32>(t3.x, t12.y));

  let c02 = sample_linear(vec2<f32>(t0.x, t3.y));
  let c12 = sample_linear(vec2<f32>(t12.x, t3.y));
  let c22 = sample_linear(vec2<f32>(t3.x, t3.y));

  let r0 = c00 * w0.x + c10 * w12.x + c20 * w3.x;
  let r1 = c01 * w0.x + c11 * w12.x + c21 * w3.x;
  let r2 = c02 * w0.x + c12 * w12.x + c22 * w3.x;
  return clamp(r0 * w0.y + r1 * w12.y + r2 * w3.y, vec3<f32>(0.0), vec3<f32>(1.0));
}

fn sample_downsample(coord_uv: vec2<f32>) -> vec3<f32> {
  let tex_size = picture_size();
  let ratio = tex_size * params.dst_pixel;
  if (max(ratio.x, ratio.y) > 4.0) {
    let step_uv = params.dst_pixel * (1.0 / 3.0);
    let sum = sample_linear(coord_uv + vec2<f32>(-step_uv.x, -step_uv.y))
            + sample_linear(coord_uv + vec2<f32>(0.0, -step_uv.y))
            + sample_linear(coord_uv + vec2<f32>(step_uv.x, -step_uv.y))
            + sample_linear(coord_uv + vec2<f32>(-step_uv.x, 0.0))
            + sample_linear(coord_uv)
            + sample_linear(coord_uv + vec2<f32>(step_uv.x, 0.0))
            + sample_linear(coord_uv + vec2<f32>(-step_uv.x, step_uv.y))
            + sample_linear(coord_uv + vec2<f32>(0.0, step_uv.y))
            + sample_linear(coord_uv + vec2<f32>(step_uv.x, step_uv.y));
    return sum * (1.0 / 9.0);
  }
  let off = params.dst_pixel * 0.25;
  let sum = sample_linear(coord_uv + vec2<f32>(-off.x, -off.y))
          + sample_linear(coord_uv + vec2<f32>(off.x, -off.y))
          + sample_linear(coord_uv + vec2<f32>(-off.x, off.y))
          + sample_linear(coord_uv + vec2<f32>(off.x, off.y));
  return sum * 0.25;
}

@fragment
fn fs_main(input: VsOut) -> @location(0) vec4<f32> {
  var color: vec3<f32>;
  if (params.mode == 0u) {
    let tex_size_i = vec2<i32>(picture_size());
    let max_coord = tex_size_i - vec2<i32>(1, 1);
    let at = clamp(vec2<i32>(floor(input.uv * vec2<f32>(tex_size_i))), vec2<i32>(0), max_coord);
    color = fetch_texel(at, max_coord);
    if (params.sharpness > 0.0) {
      let b = fetch_texel(at + vec2<i32>(0, -1), max_coord);
      let d = fetch_texel(at + vec2<i32>(-1, 0), max_coord);
      let f = fetch_texel(at + vec2<i32>(1, 0), max_coord);
      let h = fetch_texel(at + vec2<i32>(0, 1), max_coord);
      color = apply_rcas(color, b, d, f, h, params.sharpness);
    }
  } else if (params.mode == 2u || params.mode == 3u) {
    if (params.mode == 3u) {
      color = sample_downsample(input.uv);
    } else {
      color = sample_bicubic(input.uv);
    }
    if (params.sharpness > 0.0) {
      let b = sample_linear(input.uv - vec2<f32>(0.0, params.dst_pixel.y));
      let d = sample_linear(input.uv - vec2<f32>(params.dst_pixel.x, 0.0));
      let f = sample_linear(input.uv + vec2<f32>(params.dst_pixel.x, 0.0));
      let h = sample_linear(input.uv + vec2<f32>(0.0, params.dst_pixel.y));
      color = apply_rcas(color, b, d, f, h, params.sharpness);
    }
  } else {
    color = sample_linear(input.uv);
  }
  return vec4<f32>(color, 1.0);
}
`;

const WGSL_EXTERNAL = `
@group(0) @binding(1) var picture: texture_external;

fn picture_size() -> vec2<f32> {
  return vec2<f32>(textureDimensions(picture));
}

fn sample_linear(coord_uv: vec2<f32>) -> vec3<f32> {
  return textureSampleBaseClampToEdge(picture, linear_sampler, coord_uv).rgb;
}

fn fetch_texel(coord: vec2<i32>, max_coord: vec2<i32>) -> vec3<f32> {
  return textureLoad(picture, clamp(coord, vec2<i32>(0), max_coord)).rgb;
}
${WGSL_COMMON}`;

const WGSL_TEXTURE_2D = `
@group(0) @binding(1) var picture: texture_2d<f32>;

fn picture_size() -> vec2<f32> {
  return vec2<f32>(textureDimensions(picture, 0));
}

fn sample_linear(coord_uv: vec2<f32>) -> vec3<f32> {
  return textureSampleLevel(picture, linear_sampler, coord_uv, 0.0).rgb;
}

fn fetch_texel(coord: vec2<i32>, max_coord: vec2<i32>) -> vec3<f32> {
  return textureLoad(picture, clamp(coord, vec2<i32>(0), max_coord), 0).rgb;
}
${WGSL_COMMON}`;

const MODE_NEAREST = 0;
const MODE_BILINEAR = 1;
const MODE_BICUBIC = 2;
const MODE_DOWNSAMPLE = 3;
const RCAS_SHARPNESS = 0.5;
const FALLBACK_MAX_TEXTURE_SIZE = 8192;

function resolveDstSize(srcW, srcH, displayWidth, displayHeight, maxTextureSize) {
  let dstW = Number.isFinite(displayWidth) && displayWidth >= 1 ? Math.round(displayWidth) : 0;
  let dstH = Number.isFinite(displayHeight) && displayHeight >= 1 ? Math.round(displayHeight) : 0;
  if (dstW > 0 && dstH <= 0) {
    dstH = Math.max(1, Math.round((srcH * dstW) / srcW));
  } else if (dstH > 0 && dstW <= 0) {
    dstW = Math.max(1, Math.round((srcW * dstH) / srcH));
  } else if (dstW <= 0 && dstH <= 0) {
    dstW = srcW;
    dstH = srcH;
  }
  const limit = Math.max(1, maxTextureSize);
  if (dstW > limit || dstH > limit) {
    const scale = Math.min(limit / dstW, limit / dstH);
    dstW = Math.max(1, Math.floor(dstW * scale));
    dstH = Math.max(1, Math.floor(dstH * scale));
  }
  return { dstW, dstH };
}

function resolveModeAndSharpness(srcW, srcH, dstW, dstH, filter) {
  const isExact1to1 = dstW === srcW && dstH === srcH;
  const minScale = Math.min(dstW / srcW, dstH / srcH);
  const mode = isExact1to1
    ? MODE_NEAREST
    : (filter === "bilinear" ? MODE_BILINEAR : (minScale < 0.5 ? MODE_DOWNSAMPLE : MODE_BICUBIC));
  const sharpness = filter === "sharp" ? RCAS_SHARPNESS : 0;
  return { isExact1to1, mode, sharpness };
}

function shader(gl, kind, source) {
  const value = gl.createShader(kind);
  gl.shaderSource(value, source);
  gl.compileShader(value);
  if (!gl.getShaderParameter(value, gl.COMPILE_STATUS)) throw new Error("webgl shader failed");
  return value;
}

function webglRenderer(canvas, gl) {
  let texture = null;
  let dstPixelLoc = null;
  let modeLoc = null;
  let sharpnessLoc = null;
  let maxTextureSize = FALLBACK_MAX_TEXTURE_SIZE;
  let isContextLost = false;
  let allocatedWidth = 0;
  let allocatedHeight = 0;
  let currentMinFilter = null;
  let currentMagFilter = null;
  let lastFilter = "auto";
  let lastDisplayWidth = undefined;
  let lastDisplayHeight = undefined;

  function setTextureFilters(minFilter, magFilter) {
    if (minFilter !== undefined && minFilter !== currentMinFilter) {
      gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, minFilter);
      currentMinFilter = minFilter;
    }
    if (magFilter !== undefined && magFilter !== currentMagFilter) {
      gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MAG_FILTER, magFilter);
      currentMagFilter = magFilter;
    }
  }

  function setup() {
    const program = gl.createProgram();
    gl.attachShader(program, shader(gl, gl.VERTEX_SHADER, VERTEX));
    gl.attachShader(program, shader(gl, gl.FRAGMENT_SHADER, FRAGMENT));
    gl.linkProgram(program);
    if (!gl.getProgramParameter(program, gl.LINK_STATUS)) throw new Error("webgl program failed");
    gl.useProgram(program);

    const vertices = gl.createBuffer();
    gl.bindBuffer(gl.ARRAY_BUFFER, vertices);
    gl.bufferData(gl.ARRAY_BUFFER, new Float32Array([-1, -1, 1, -1, -1, 1, 1, 1]), gl.STATIC_DRAW);
    const position = gl.getAttribLocation(program, "position");
    gl.enableVertexAttribArray(position);
    gl.vertexAttribPointer(position, 2, gl.FLOAT, false, 0, 0);

    texture = gl.createTexture();
    gl.bindTexture(gl.TEXTURE_2D, texture);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_S, gl.CLAMP_TO_EDGE);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_T, gl.CLAMP_TO_EDGE);
    currentMinFilter = null;
    currentMagFilter = null;
    setTextureFilters(gl.LINEAR, gl.LINEAR);
    gl.pixelStorei(gl.UNPACK_FLIP_Y_WEBGL, false);

    dstPixelLoc = gl.getUniformLocation(program, "dstPixel");
    modeLoc = gl.getUniformLocation(program, "mode");
    sharpnessLoc = gl.getUniformLocation(program, "sharpness");
    const reportedMax = typeof gl.getParameter === "function" && gl.MAX_TEXTURE_SIZE !== undefined
      ? gl.getParameter(gl.MAX_TEXTURE_SIZE)
      : 0;
    maxTextureSize = Number.isFinite(reportedMax) && reportedMax > 0 ? reportedMax : FALLBACK_MAX_TEXTURE_SIZE;
    allocatedWidth = 0;
    allocatedHeight = 0;
  }

  setup();

  if (typeof canvas.addEventListener === "function") {
    canvas.addEventListener("webglcontextlost", (event) => {
      event?.preventDefault?.();
      isContextLost = true;
    });
    canvas.addEventListener("webglcontextrestored", () => {
      try {
        setup();
        isContextLost = false;
      } catch (_error) {
        isContextLost = true;
      }
    });
  }

  function render(filter, displayWidth, displayHeight) {
    const srcW = allocatedWidth;
    const srcH = allocatedHeight;
    if (srcW < 1 || srcH < 1) return;
    const { dstW, dstH } = resolveDstSize(srcW, srcH, displayWidth, displayHeight, maxTextureSize);
    if (canvas.width !== dstW || canvas.height !== dstH) {
      canvas.width = dstW;
      canvas.height = dstH;
    }
    gl.viewport(0, 0, dstW, dstH);
    gl.bindTexture(gl.TEXTURE_2D, texture);

    const { isExact1to1, mode, sharpness } = resolveModeAndSharpness(srcW, srcH, dstW, dstH, filter);
    const nearest = gl.NEAREST ?? gl.LINEAR;
    const texFilter = isExact1to1 ? nearest : gl.LINEAR;
    setTextureFilters(texFilter, texFilter);

    gl.uniform2f(dstPixelLoc, 1 / dstW, 1 / dstH);
    gl.uniform1i?.(modeLoc, mode);
    gl.uniform1f(sharpnessLoc, sharpness);
    gl.drawArrays(gl.TRIANGLE_STRIP, 0, 4);
  }

  return {
    supportsSharp: true,
    backend: "webgl2",
    draw(image, width, height, filter = "auto", displayWidth, displayHeight) {
      if (isContextLost || gl.isContextLost?.()) return;
      gl.bindTexture(gl.TEXTURE_2D, texture);
      if (
        allocatedWidth === width &&
        allocatedHeight === height &&
        typeof gl.texSubImage2D === "function"
      ) {
        gl.texSubImage2D(gl.TEXTURE_2D, 0, 0, 0, gl.RGBA, gl.UNSIGNED_BYTE, image);
      } else {
        gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, gl.RGBA, gl.UNSIGNED_BYTE, image);
        allocatedWidth = width;
        allocatedHeight = height;
      }
      lastFilter = filter ?? "auto";
      lastDisplayWidth = displayWidth;
      lastDisplayHeight = displayHeight;
      render(lastFilter, lastDisplayWidth, lastDisplayHeight);
    },
    redraw(filter = lastFilter, displayWidth = lastDisplayWidth, displayHeight = lastDisplayHeight) {
      lastFilter = filter ?? "auto";
      lastDisplayWidth = displayWidth;
      lastDisplayHeight = displayHeight;
      if (isContextLost || gl.isContextLost?.()) return;
      render(lastFilter, lastDisplayWidth, lastDisplayHeight);
    },
  };
}

function isImageBitmap(image) {
  return typeof globalThis.ImageBitmap === "function" && image instanceof globalThis.ImageBitmap;
}

function webgpuRenderer(canvas, gpu, device, context) {
  const format = typeof gpu.getPreferredCanvasFormat === "function"
    ? gpu.getPreferredCanvasFormat()
    : "bgra8unorm";
  context.configure({
    device,
    format,
    alphaMode: "opaque",
  });

  const reportedMax = device.limits?.maxTextureDimension2D;
  const maxTextureSize = Number.isFinite(reportedMax) && reportedMax > 0
    ? reportedMax
    : FALLBACK_MAX_TEXTURE_SIZE;

  const sampler = device.createSampler({
    magFilter: "linear",
    minFilter: "linear",
    addressModeU: "clamp-to-edge",
    addressModeV: "clamp-to-edge",
  });

  const bufferUsageUniform = globalThis.GPUBufferUsage?.UNIFORM ?? 0x0040;
  const bufferUsageCopyDst = globalThis.GPUBufferUsage?.COPY_DST ?? 0x0008;
  const uniformBuffer = device.createBuffer({
    size: 32,
    usage: bufferUsageUniform | bufferUsageCopyDst,
  });

  const paramsBuf = new ArrayBuffer(32);
  const paramsF32 = new Float32Array(paramsBuf);
  const paramsU32 = new Uint32Array(paramsBuf);

  function buildPipeline(code) {
    const module = device.createShaderModule({ code });
    return device.createRenderPipeline({
      layout: "auto",
      vertex: { module, entryPoint: "vs_main" },
      fragment: {
        module,
        entryPoint: "fs_main",
        targets: [{ format }],
      },
      primitive: { topology: "triangle-strip" },
    });
  }

  const externalPipeline = buildPipeline(WGSL_EXTERNAL);
  const externalLayout = externalPipeline.getBindGroupLayout(0);
  let texture2dPipeline = null;
  let texture2dLayout = null;
  let retainedTexture = null;
  let retainedBindGroup = null;
  let retainedWidth = 0;
  let retainedHeight = 0;
  let lastFilter = "auto";
  let lastDisplayWidth = undefined;
  let lastDisplayHeight = undefined;
  let isDisposed = false;

  function ensureTexture2d(width, height) {
    if (!texture2dPipeline) {
      texture2dPipeline = buildPipeline(WGSL_TEXTURE_2D);
      texture2dLayout = texture2dPipeline.getBindGroupLayout(0);
    }
    if (retainedTexture && retainedWidth === width && retainedHeight === height) {
      return;
    }
    retainedTexture?.destroy?.();
    const texBinding = globalThis.GPUTextureUsage?.TEXTURE_BINDING ?? 0x04;
    const copyDst = globalThis.GPUTextureUsage?.COPY_DST ?? 0x02;
    const renderAttachment = globalThis.GPUTextureUsage?.RENDER_ATTACHMENT ?? 0x10;
    retainedTexture = device.createTexture({
      size: [width, height, 1],
      format: "rgba8unorm",
      usage: texBinding | copyDst | renderAttachment,
    });
    retainedWidth = width;
    retainedHeight = height;
    retainedBindGroup = device.createBindGroup({
      layout: texture2dLayout,
      entries: [
        { binding: 0, resource: sampler },
        { binding: 1, resource: retainedTexture.createView() },
        { binding: 2, resource: { buffer: uniformBuffer } },
      ],
    });
  }

  function submitPass(pipeline, bindGroup, srcW, srcH, filter, displayWidth, displayHeight) {
    const { dstW, dstH } = resolveDstSize(srcW, srcH, displayWidth, displayHeight, maxTextureSize);
    if (canvas.width !== dstW || canvas.height !== dstH) {
      canvas.width = dstW;
      canvas.height = dstH;
    }
    const { mode, sharpness } = resolveModeAndSharpness(srcW, srcH, dstW, dstH, filter);
    paramsF32[0] = 1 / dstW;
    paramsF32[1] = 1 / dstH;
    paramsF32[2] = srcW;
    paramsF32[3] = srcH;
    paramsU32[4] = mode;
    paramsF32[5] = sharpness;
    paramsF32[6] = 0;
    paramsF32[7] = 0;
    device.queue.writeBuffer(uniformBuffer, 0, paramsBuf);

    const view = context.getCurrentTexture().createView();
    const encoder = device.createCommandEncoder();
    const pass = encoder.beginRenderPass({
      colorAttachments: [
        {
          view,
          loadOp: "clear",
          storeOp: "store",
          clearValue: { r: 0, g: 0, b: 0, a: 1 },
        },
      ],
    });
    pass.setPipeline(pipeline);
    pass.setBindGroup(0, bindGroup);
    pass.draw(4);
    pass.end();
    device.queue.submit([encoder.finish()]);
  }

  function drawExternal(image, width, height, filter, displayWidth, displayHeight) {
    const externalTexture = device.importExternalTexture({ source: image });
    const bindGroup = device.createBindGroup({
      layout: externalLayout,
      entries: [
        { binding: 0, resource: sampler },
        { binding: 1, resource: externalTexture },
        { binding: 2, resource: { buffer: uniformBuffer } },
      ],
    });
    submitPass(externalPipeline, bindGroup, width, height, filter, displayWidth, displayHeight);
  }

  function drawCopied(image, width, height, filter, displayWidth, displayHeight) {
    ensureTexture2d(width, height);
    device.queue.copyExternalImageToTexture(
      { source: image },
      { texture: retainedTexture },
      [width, height],
    );
    submitPass(texture2dPipeline, retainedBindGroup, width, height, filter, displayWidth, displayHeight);
  }

  return {
    supportsSharp: true,
    backend: "webgpu",
    draw(image, width, height, filter = "auto", displayWidth, displayHeight) {
      if (isDisposed) return;
      lastFilter = filter ?? "auto";
      lastDisplayWidth = displayWidth;
      lastDisplayHeight = displayHeight;
      if (isImageBitmap(image) && typeof device.queue?.copyExternalImageToTexture === "function") {
        drawCopied(image, width, height, lastFilter, lastDisplayWidth, lastDisplayHeight);
        return;
      }
      try {
        drawExternal(image, width, height, lastFilter, lastDisplayWidth, lastDisplayHeight);
      } catch (error) {
        if (error instanceof TypeError && typeof device.queue?.copyExternalImageToTexture === "function") {
          drawCopied(image, width, height, lastFilter, lastDisplayWidth, lastDisplayHeight);
          return;
        }
        throw error;
      }
    },
    redraw(filter = lastFilter, displayWidth = lastDisplayWidth, displayHeight = lastDisplayHeight) {
      lastFilter = filter ?? "auto";
      lastDisplayWidth = displayWidth;
      lastDisplayHeight = displayHeight;
      if (isDisposed || !retainedBindGroup || retainedWidth < 1 || retainedHeight < 1) return;
      submitPass(texture2dPipeline, retainedBindGroup, retainedWidth, retainedHeight, lastFilter, lastDisplayWidth, lastDisplayHeight);
    },
    dispose() {
      isDisposed = true;
      retainedTexture?.destroy?.();
      retainedTexture = null;
      retainedBindGroup = null;
      uniformBuffer?.destroy?.();
      try {
        context.unconfigure?.();
      } catch (_error) {
      }
    },
  };
}

function createWebglOr2dRenderer(canvas) {
  // Keep `desynchronized` off so intermittent 0 fps idle desktop frames never flicker black when
  // combined with `preserveDrawingBuffer: false`, while requesting high-performance GPU selection.
  const baseOptions = {
    alpha: false,
    antialias: false,
    depth: false,
    preserveDrawingBuffer: false,
  };
  let gl = null;
  for (const options of [{ ...baseOptions, powerPreference: "high-performance" }, baseOptions]) {
    try {
      gl = canvas.getContext("webgl2", options);
    } catch (_error) {
      gl = null;
    }
    if (gl) break;
  }
  if (gl && typeof gl.createProgram === "function") {
    try {
      return webglRenderer(canvas, gl);
    } catch (error) {
      gl.getExtension?.("WEBGL_lose_context")?.loseContext();
      throw error;
    }
  }
  const context = canvas.getContext("2d", { alpha: false });
  if (!context) {
    throw new Error("2d canvas context unavailable");
  }
  return {
    supportsSharp: false,
    backend: "2d",
    draw(image, width, height) {
      if (canvas.width !== width || canvas.height !== height) {
        canvas.width = width;
        canvas.height = height;
      }
      context.drawImage(image, 0, 0, width, height);
    },
    redraw() {},
  };
}

async function acquireGpuDevice(gpu) {
  let adapter = null;
  try {
    adapter = await gpu.requestAdapter({ powerPreference: "high-performance" });
  } catch (_error) {
    adapter = null;
  }
  if (!adapter) {
    try {
      adapter = await gpu.requestAdapter();
    } catch (_error) {
      adapter = null;
    }
  }
  if (!adapter || typeof adapter.requestDevice !== "function") return null;
  let device = null;
  try {
    device = await adapter.requestDevice();
  } catch (_error) {
    device = null;
  }
  if (
    !device ||
    typeof device.importExternalTexture !== "function" ||
    typeof device.createShaderModule !== "function" ||
    typeof device.createRenderPipeline !== "function" ||
    typeof device.createCommandEncoder !== "function" ||
    !device.queue
  ) {
    device?.destroy?.();
    return null;
  }
  return device;
}

export function createPictureRenderer(canvas, { gpu = globalThis.navigator?.gpu, onFallback } = {}) {
  if (!gpu || typeof gpu.requestAdapter !== "function") {
    const syncRenderer = createWebglOr2dRenderer(canvas);
    syncRenderer.ready = Promise.resolve(syncRenderer);
    return syncRenderer;
  }

  let delegate = null;
  let currentBackend = "pending";
  let currentSupportsSharp = true;
  let lastFilter = "auto";
  let lastDisplayWidth = undefined;
  let lastDisplayHeight = undefined;
  let gpuContext = null;

  function tryActivateFallback(reason) {
    try {
      const fallback = createWebglOr2dRenderer(canvas);
      delegate = fallback;
      currentBackend = fallback.backend;
      currentSupportsSharp = fallback.supportsSharp;
      onFallback?.({ reason, backend: fallback.backend, supportsSharp: fallback.supportsSharp });
      return true;
    } catch (_error) {
      return false;
    }
  }

  function attachDeviceLost(device, gpuRenderer) {
    if (!device.lost || typeof device.lost.then !== "function") return;
    device.lost.then(
      async (info) => {
        if (delegate !== gpuRenderer) return;
        gpuRenderer.dispose();
        delegate = null;
        if (tryActivateFallback("device-lost")) return;
        if (info?.reason === "destroyed" || !gpuContext) return;
        try {
          const recoveredDevice = await acquireGpuDevice(gpu);
          if (!recoveredDevice || delegate !== null) {
            recoveredDevice?.destroy?.();
            return;
          }
          const recovered = webgpuRenderer(canvas, gpu, recoveredDevice, gpuContext);
          delegate = recovered;
          currentBackend = "webgpu";
          currentSupportsSharp = true;
          attachDeviceLost(recoveredDevice, recovered);
        } catch (_error) {
          tryActivateFallback("device-lost");
        }
      },
      () => {},
    );
  }

  const ready = (async () => {
    const device = await acquireGpuDevice(gpu);
    if (device) {
      let context = null;
      try {
        context = canvas.getContext("webgpu");
      } catch (_error) {
        context = null;
      }
      if (
        context &&
        typeof context.configure === "function" &&
        typeof context.getCurrentTexture === "function"
      ) {
        try {
          const gpuRenderer = webgpuRenderer(canvas, gpu, device, context);
          gpuContext = context;
          delegate = gpuRenderer;
          currentBackend = "webgpu";
          currentSupportsSharp = true;
          attachDeviceLost(device, gpuRenderer);
          return facade;
        } catch (_error) {
          try {
            context.unconfigure?.();
          } catch (_unconfigureError) {
          }
          device.destroy?.();
        }
      } else {
        device.destroy?.();
      }
    }
    const fallback = createWebglOr2dRenderer(canvas);
    delegate = fallback;
    currentBackend = fallback.backend;
    currentSupportsSharp = fallback.supportsSharp;
    onFallback?.({ reason: "init-fallback", backend: fallback.backend, supportsSharp: fallback.supportsSharp });
    return facade;
  })();

  const facade = {
    get supportsSharp() {
      return currentSupportsSharp;
    },
    get backend() {
      return currentBackend;
    },
    ready,
    draw(image, width, height, filter = "auto", displayWidth, displayHeight) {
      lastFilter = filter ?? "auto";
      lastDisplayWidth = displayWidth;
      lastDisplayHeight = displayHeight;
      if (!delegate) return;
      try {
        delegate.draw(image, width, height, lastFilter, lastDisplayWidth, lastDisplayHeight);
      } catch (error) {
        if (currentBackend === "webgpu") {
          delegate.dispose?.();
          delegate = null;
          if (tryActivateFallback("draw-error")) {
            delegate.draw(image, width, height, lastFilter, lastDisplayWidth, lastDisplayHeight);
            return;
          }
        }
        throw error;
      }
    },
    redraw(filter = lastFilter, displayWidth = lastDisplayWidth, displayHeight = lastDisplayHeight) {
      lastFilter = filter ?? "auto";
      lastDisplayWidth = displayWidth;
      lastDisplayHeight = displayHeight;
      delegate?.redraw?.(lastFilter, lastDisplayWidth, lastDisplayHeight);
    },
  };

  return facade;
}
