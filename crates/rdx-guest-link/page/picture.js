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
uniform int mipLevel;
uniform float sharpness;
in vec2 uv;
out vec4 fragColor;

const float PI = 3.141592653589793;

float lanczos2(float x) {
  float ax = abs(x);
  if (ax < 1e-5) return 1.0;
  if (ax >= 2.0) return 0.0;
  float px = PI * ax;
  return (sin(px) / px) * (sin(px * 0.5) / (px * 0.5));
}

vec3 fetchTexel(ivec2 coord, ivec2 maxCoord, int level) {
  return texelFetch(picture, clamp(coord, ivec2(0), maxCoord), level).rgb;
}

vec3 sampleLanczos2(vec2 coordUv, int level) {
  ivec2 texSize = textureSize(picture, level);
  vec2 p = coordUv * vec2(texSize) - 0.5;
  ivec2 base = ivec2(floor(p));
  vec2 f = p - vec2(base);
  ivec2 maxCoord = texSize - 1;

  vec4 wx = vec4(lanczos2(f.x + 1.0), lanczos2(f.x), lanczos2(1.0 - f.x), lanczos2(2.0 - f.x));
  wx /= (wx.x + wx.y + wx.z + wx.w);
  vec4 wy = vec4(lanczos2(f.y + 1.0), lanczos2(f.y), lanczos2(1.0 - f.y), lanczos2(2.0 - f.y));
  wy /= (wy.x + wy.y + wy.z + wy.w);

  vec3 r0 = wx.x * fetchTexel(base + ivec2(-1, -1), maxCoord, level)
          + wx.y * fetchTexel(base + ivec2(0, -1), maxCoord, level)
          + wx.z * fetchTexel(base + ivec2(1, -1), maxCoord, level)
          + wx.w * fetchTexel(base + ivec2(2, -1), maxCoord, level);

  vec3 t00 = fetchTexel(base + ivec2(0, 0), maxCoord, level);
  vec3 t10 = fetchTexel(base + ivec2(1, 0), maxCoord, level);
  vec3 r1 = wx.x * fetchTexel(base + ivec2(-1, 0), maxCoord, level)
          + wx.y * t00
          + wx.z * t10
          + wx.w * fetchTexel(base + ivec2(2, 0), maxCoord, level);

  vec3 t01 = fetchTexel(base + ivec2(0, 1), maxCoord, level);
  vec3 t11 = fetchTexel(base + ivec2(1, 1), maxCoord, level);
  vec3 r2 = wx.x * fetchTexel(base + ivec2(-1, 1), maxCoord, level)
          + wx.y * t01
          + wx.z * t11
          + wx.w * fetchTexel(base + ivec2(2, 1), maxCoord, level);

  vec3 r3 = wx.x * fetchTexel(base + ivec2(-1, 2), maxCoord, level)
          + wx.y * fetchTexel(base + ivec2(0, 2), maxCoord, level)
          + wx.z * fetchTexel(base + ivec2(1, 2), maxCoord, level)
          + wx.w * fetchTexel(base + ivec2(2, 2), maxCoord, level);

  vec3 color = wy.x * r0 + wy.y * r1 + wy.z * r2 + wy.w * r3;
  vec3 min2 = min(min(t00, t10), min(t01, t11));
  vec3 max2 = max(max(t00, t10), max(t01, t11));
  return clamp(color, min2, max2);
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
      vec3 b = fetchTexel(at + ivec2(0, -1), maxCoord, 0);
      vec3 d = fetchTexel(at + ivec2(-1, 0), maxCoord, 0);
      vec3 f = fetchTexel(at + ivec2(1, 0), maxCoord, 0);
      vec3 h = fetchTexel(at + ivec2(0, 1), maxCoord, 0);
      color = applyRcas(color, b, d, f, h, sharpness);
    }
  } else if (mode == 2) {
    color = sampleLanczos2(uv, mipLevel);
    if (sharpness > 0.0) {
      float lod = float(mipLevel);
      vec3 b = textureLod(picture, uv - vec2(0.0, dstPixel.y), lod).rgb;
      vec3 d = textureLod(picture, uv - vec2(dstPixel.x, 0.0), lod).rgb;
      vec3 f = textureLod(picture, uv + vec2(dstPixel.x, 0.0), lod).rgb;
      vec3 h = textureLod(picture, uv + vec2(0.0, dstPixel.y), lod).rgb;
      color = applyRcas(color, b, d, f, h, sharpness);
    }
  } else {
    color = texture(picture, uv).rgb;
  }
  fragColor = vec4(color, 1.0);
}`;

const MODE_NEAREST = 0;
const MODE_BILINEAR = 1;
const MODE_LANCZOS2 = 2;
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
  let mipLevelLoc = null;
  let sharpnessLoc = null;
  let maxTextureSize = FALLBACK_MAX_TEXTURE_SIZE;
  let isContextLost = false;
  let allocatedWidth = 0;
  let allocatedHeight = 0;
  let hasMipmaps = false;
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
    mipLevelLoc = gl.getUniformLocation(program, "mipLevel");
    sharpnessLoc = gl.getUniformLocation(program, "sharpness");
    const reportedMax = typeof gl.getParameter === "function" && gl.MAX_TEXTURE_SIZE !== undefined
      ? gl.getParameter(gl.MAX_TEXTURE_SIZE)
      : 0;
    maxTextureSize = Number.isFinite(reportedMax) && reportedMax > 0 ? reportedMax : FALLBACK_MAX_TEXTURE_SIZE;
    allocatedWidth = 0;
    allocatedHeight = 0;
    hasMipmaps = false;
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

    const isExact1to1 = dstW === srcW && dstH === srcH;
    const minScale = Math.min(dstW / srcW, dstH / srcH);
    const canMipmap = typeof gl.generateMipmap === "function" && gl.LINEAR_MIPMAP_LINEAR !== undefined;
    let mipLevel = 0;
    if (!isExact1to1 && minScale < 0.5 && canMipmap) {
      const maxLevel = Math.floor(Math.log2(Math.max(srcW, srcH)));
      if (maxLevel >= 1) {
        mipLevel = Math.max(1, Math.min(maxLevel, Math.floor(Math.log2(1 / minScale))));
        if (!hasMipmaps) {
          gl.generateMipmap(gl.TEXTURE_2D);
          hasMipmaps = true;
        }
      }
    }

    const nearest = gl.NEAREST ?? gl.LINEAR;
    const minFilter = isExact1to1 ? nearest : (mipLevel > 0 ? gl.LINEAR_MIPMAP_LINEAR : gl.LINEAR);
    const magFilter = isExact1to1 ? nearest : gl.LINEAR;
    setTextureFilters(minFilter, magFilter);

    const mode = isExact1to1
      ? MODE_NEAREST
      : (filter === "bilinear" ? MODE_BILINEAR : MODE_LANCZOS2);
    const rcas = filter === "sharp" ? RCAS_SHARPNESS : 0;

    gl.uniform2f(dstPixelLoc, 1 / dstW, 1 / dstH);
    gl.uniform1i?.(modeLoc, mode);
    gl.uniform1i?.(mipLevelLoc, mipLevel);
    gl.uniform1f(sharpnessLoc, rcas);
    gl.drawArrays(gl.TRIANGLE_STRIP, 0, 4);
  }

  return {
    supportsSharp: true,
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
      hasMipmaps = false;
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

export function createPictureRenderer(canvas) {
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
