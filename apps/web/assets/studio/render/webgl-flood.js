// MapLibre GL JS v5 Custom WebGL2 Flood Renderer
// Renders Float32 hydraulic grids directly on the GPU with zero OES_texture_float_linear
// dependency, exact WGS84 inverse-Mercator latitude alignment, mask-aware 4-tap bilinear
// interpolation, and premultiplied alpha compositing.

const PI = Math.PI;
const RAD_TO_DEG = 180.0 / PI;
const DEG_TO_RAD = PI / 180.0;
const MAX_MERCATOR_LAT = 85.05112877980659;

export const FLOOD_MODE = Object.freeze({
  depth: 0,
  velocity: 1,
  hazard: 2,
  arrival: 3,
  diff: 4,
});

export function modeToIndex(mode) {
  if (typeof mode === 'number' && Number.isInteger(mode) && mode >= 0 && mode <= 4) {
    return mode;
  }
  if (typeof mode === 'string') {
    const key = mode.toLowerCase();
    if (Object.prototype.hasOwnProperty.call(FLOOD_MODE, key)) {
      return FLOOD_MODE[key];
    }
  }
  return FLOOD_MODE.depth;
}

export function lngToMercX(lon) {
  return (Number(lon) + 180.0) / 360.0;
}

export function latToMercY(lat) {
  const clamped = Math.max(-MAX_MERCATOR_LAT, Math.min(MAX_MERCATOR_LAT, Number(lat)));
  const rad = clamped * DEG_TO_RAD;
  const sinVal = Math.sin(rad);
  const y = 0.5 - Math.log((1.0 + sinVal) / (1.0 - sinVal)) / (4.0 * PI);
  return Math.max(0.0, Math.min(1.0, y));
}

export function mercYToLat(mercY) {
  return Math.atan(Math.sinh(PI * (1.0 - 2.0 * Number(mercY)))) * RAD_TO_DEG;
}

export function computeZoomOpacity(baseOpacity, zoom) {
  const hi = Math.max(0.1, Math.min(1.0, Number.isFinite(baseOpacity) ? baseOpacity : 0.95));
  const lo = Math.min(hi, Math.max(0.45, hi * 0.58));
  if (!Number.isFinite(zoom) || zoom <= 11.0) return hi;
  if (zoom >= 13.5) return lo;
  const t = (zoom - 11.0) / (13.5 - 11.0);
  return hi + t * (lo - hi);
}

export function boundsIntersect(slotBounds, viewBounds) {
  if (!Array.isArray(slotBounds) || slotBounds.length < 4) return false;
  if (!viewBounds) return true;
  const [sWest, sSouth, sEast, sNorth] = slotBounds;
  const vWest = typeof viewBounds.getWest === 'function' ? viewBounds.getWest() : viewBounds[0];
  const vSouth = typeof viewBounds.getSouth === 'function' ? viewBounds.getSouth() : viewBounds[1];
  const vEast = typeof viewBounds.getEast === 'function' ? viewBounds.getEast() : viewBounds[2];
  const vNorth = typeof viewBounds.getNorth === 'function' ? viewBounds.getNorth() : viewBounds[3];
  if (![vWest, vSouth, vEast, vNorth].every(Number.isFinite)) return true;
  return !(sEast < vWest || sWest > vEast || sNorth < vSouth || sSouth > vNorth);
}

export function sortSlotsCoarseToFine(slotList) {
  return [...slotList].sort((a, b) => {
    const dxA = Number.isFinite(Number(a?.dxM)) ? Number(a.dxM) : 500;
    const dxB = Number.isFinite(Number(b?.dxM)) ? Number(b.dxM) : 500;
    if (dxB !== dxA) return dxB - dxA;
    return String(a?.id || '').localeCompare(String(b?.id || ''));
  });
}

const VERT_SRC = `#version 300 es
precision highp float;

layout(location = 0) in vec2 a_pos;

uniform mat4 u_matrix;
uniform vec4 u_merc_bounds; // (mercWest, mercNorth, mercEast, mercSouth)

out float v_u;
out float v_merc_y;

void main() {
  float mx = mix(u_merc_bounds.x, u_merc_bounds.z, a_pos.x);
  float my = mix(u_merc_bounds.y, u_merc_bounds.w, a_pos.y);
  v_u = a_pos.x;
  v_merc_y = my;
  gl_Position = u_matrix * vec4(mx, my, 0.0, 1.0);
}
`;

const FRAG_SRC = `#version 300 es
precision highp float;

in float v_u;
in float v_merc_y;

uniform sampler2D u_field;
uniform sampler2D u_mask;
uniform vec2 u_lat_bounds;     // (south, north)
uniform vec2 u_grid_size;      // (cols, rows)
uniform float u_row_origin_north; // 1.0 if row 0 = north, 0.0 if row 0 = south
uniform int u_mode;            // 0=depth, 1=velocity, 2=hazard, 3=arrival, 4=diff
uniform float u_min_depth;
uniform float u_duration_s;
uniform float u_opacity;
uniform float u_swipe_x;       // 0..1 screen-space horizontal clip
uniform float u_canvas_width;

out vec4 fragColor;

const float PI_F = 3.14159265358979323846;

vec4 colorDepth(float h, float cut) {
  if (h < cut) discard;
  float fade = clamp((h - cut) / 0.04, 0.0, 1.0);

  vec4 c0 = vec4(103.0 / 255.0, 232.0 / 255.0, 249.0 / 255.0, 150.0 / 255.0);
  vec4 c1 = vec4(  6.0 / 255.0, 182.0 / 255.0, 212.0 / 255.0, 192.0 / 255.0);
  vec4 c2 = vec4( 37.0 / 255.0,  99.0 / 255.0, 235.0 / 255.0, 224.0 / 255.0);
  vec4 c3 = vec4( 99.0 / 255.0,  56.0 / 255.0, 238.0 / 255.0, 238.0 / 255.0);
  vec4 c4 = vec4( 82.0 / 255.0,  28.0 / 255.0, 164.0 / 255.0, 246.0 / 255.0);
  vec4 c5 = vec4( 41.0 / 255.0,   7.0 / 255.0,  72.0 / 255.0, 252.0 / 255.0);

  if (h >= 4.0) return c5;

  float s0 = min(cut, 0.299);
  vec4 outC;
  if (h <= 0.30) {
    float k = clamp((h - s0) / max(1e-4, 0.30 - s0), 0.0, 1.0);
    outC = mix(c0, c1, k);
  } else if (h <= 0.60) {
    outC = mix(c1, c2, (h - 0.30) / 0.30);
  } else if (h <= 1.20) {
    outC = mix(c2, c3, (h - 0.60) / 0.60);
  } else if (h <= 2.40) {
    outC = mix(c3, c4, (h - 1.20) / 1.20);
  } else {
    outC = mix(c4, c5, (h - 2.40) / 1.60);
  }
  outC.a *= fade;
  return outC;
}

vec4 colorVelocity(float v) {
  if (v < 0.04) discard;
  float fade = smoothstep(0.04, 0.16, v);
  float t = clamp(v / 1.4, 0.0, 1.0);
  vec4 c0 = vec4(45.0 / 255.0, 212.0 / 255.0, 191.0 / 255.0, 155.0 / 255.0);
  vec4 c1 = vec4( 2.0 / 255.0, 132.0 / 255.0, 199.0 / 255.0, 210.0 / 255.0);
  vec4 c2 = vec4(79.0 / 255.0,  70.0 / 255.0, 229.0 / 255.0, 240.0 / 255.0);
  vec4 outC = t < 0.5 ? mix(c0, c1, t * 2.0) : mix(c1, c2, (t - 0.5) * 2.0);
  outC.a *= fade;
  return outC;
}

vec4 colorHazard(float hr) {
  if (hr < 0.04) discard;
  if (hr < 0.75) return vec4( 56.0 / 255.0, 189.0 / 255.0, 248.0 / 255.0, 165.0 / 255.0);
  if (hr < 1.25) return vec4(250.0 / 255.0, 204.0 / 255.0,  21.0 / 255.0, 195.0 / 255.0);
  if (hr < 2.00) return vec4(249.0 / 255.0, 115.0 / 255.0,  22.0 / 255.0, 215.0 / 255.0);
  return vec4(225.0 / 255.0, 29.0 / 255.0, 72.0 / 255.0, 232.0 / 255.0);
}

vec4 colorArrival(float onsetS, float maxT) {
  if (onsetS < 0.0) discard;
  float frac = clamp(onsetS / max(1.0, maxT), 0.0, 1.0);
  if (frac < 0.25) return vec4(225.0 / 255.0,  29.0 / 255.0,  72.0 / 255.0, 215.0 / 255.0);
  if (frac < 0.50) return vec4(249.0 / 255.0, 115.0 / 255.0,  22.0 / 255.0, 200.0 / 255.0);
  if (frac < 0.75) return vec4(250.0 / 255.0, 204.0 / 255.0,  21.0 / 255.0, 185.0 / 255.0);
  return vec4(56.0 / 255.0, 189.0 / 255.0, 248.0 / 255.0, 175.0 / 255.0);
}

vec4 colorDiff(float d) {
  if (abs(d) < 0.02) discard;
  float mag = clamp(abs(d) / 0.30, 0.0, 1.0);
  float a = (110.0 + mag * 125.0) / 255.0;
  if (d < 0.0) {
    return vec4(13.0 / 255.0, 148.0 / 255.0, 136.0 / 255.0, a);
  }
  return vec4(225.0 / 255.0, 29.0 / 255.0, 72.0 / 255.0, a);
}

void main() {
  if (u_swipe_x < 0.9999 && (gl_FragCoord.x / max(1.0, u_canvas_width)) > u_swipe_x) {
    discard;
  }

  float latRad = atan(sinh(PI_F * (1.0 - 2.0 * v_merc_y)));
  float lat = latRad * (180.0 / PI_F);
  float south = u_lat_bounds.x;
  float north = u_lat_bounds.y;
  float span = max(1e-9, north - south);
  float v = u_row_origin_north > 0.5
    ? (north - lat) / span
    : (lat - south) / span;

  if (v_u < 0.0 || v_u > 1.0 || v < 0.0 || v > 1.0) {
    discard;
  }

  ivec2 dims = ivec2(u_grid_size);
  ivec2 pNearest = clamp(ivec2(floor(vec2(v_u * u_grid_size.x, v * u_grid_size.y))), ivec2(0), dims - ivec2(1));
  if (texelFetch(u_mask, pNearest, 0).r <= 0.5) {
    discard;
  }

  float val;
  if (u_mode == 2 || u_mode == 3) {
    // Exact nearest-neighbor for discrete hazard classes and arrival sentinel (-1.0)
    val = texelFetch(u_field, pNearest, 0).r;
  } else {
    // Mask-aware 4-tap manual bilinear interpolation (zero OES_texture_float_linear dependency)
    vec2 f = clamp(vec2(v_u * u_grid_size.x - 0.5, v * u_grid_size.y - 0.5), vec2(0.0), u_grid_size - vec2(1.0));
    ivec2 p0 = ivec2(floor(f));
    ivec2 p1 = min(p0 + ivec2(1), dims - ivec2(1));
    vec2 t = f - vec2(p0);

    float w00 = (1.0 - t.x) * (1.0 - t.y);
    float w10 = t.x * (1.0 - t.y);
    float w01 = (1.0 - t.x) * t.y;
    float w11 = t.x * t.y;

    float m00 = texelFetch(u_mask, ivec2(p0.x, p0.y), 0).r > 0.5 ? w00 : 0.0;
    float m10 = texelFetch(u_mask, ivec2(p1.x, p0.y), 0).r > 0.5 ? w10 : 0.0;
    float m01 = texelFetch(u_mask, ivec2(p0.x, p1.y), 0).r > 0.5 ? w01 : 0.0;
    float m11 = texelFetch(u_mask, ivec2(p1.x, p1.y), 0).r > 0.5 ? w11 : 0.0;

    float wsum = m00 + m10 + m01 + m11;
    if (wsum <= 0.0) {
      discard;
    }

    float f00 = texelFetch(u_field, ivec2(p0.x, p0.y), 0).r;
    float f10 = texelFetch(u_field, ivec2(p1.x, p0.y), 0).r;
    float f01 = texelFetch(u_field, ivec2(p0.x, p1.y), 0).r;
    float f11 = texelFetch(u_field, ivec2(p1.x, p1.y), 0).r;
    val = (f00 * m00 + f10 * m10 + f01 * m01 + f11 * m11) / wsum;
  }

  vec4 rgba;
  if (u_mode == 0) {
    rgba = colorDepth(val, u_min_depth);
  } else if (u_mode == 1) {
    rgba = colorVelocity(val);
  } else if (u_mode == 2) {
    rgba = colorHazard(val);
  } else if (u_mode == 3) {
    rgba = colorArrival(val, u_duration_s);
  } else {
    rgba = colorDiff(val);
  }

  float finalAlpha = clamp(rgba.a * u_opacity, 0.0, 1.0);
  if (finalAlpha <= 0.001) {
    discard;
  }
  fragColor = vec4(rgba.rgb * finalAlpha, finalAlpha);
}
`;

function compileShader(gl, type, src) {
  const shader = gl.createShader(type);
  if (!shader) return null;
  gl.shaderSource(shader, src);
  gl.compileShader(shader);
  if (!gl.getShaderParameter(shader, gl.COMPILE_STATUS)) {
    gl.deleteShader(shader);
    return null;
  }
  return shader;
}

function createProgram(gl) {
  const vs = compileShader(gl, gl.VERTEX_SHADER, VERT_SRC);
  const fs = compileShader(gl, gl.FRAGMENT_SHADER, FRAG_SRC);
  if (!vs || !fs) {
    if (vs) gl.deleteShader(vs);
    if (fs) gl.deleteShader(fs);
    return null;
  }
  const prog = gl.createProgram();
  if (!prog) {
    gl.deleteShader(vs);
    gl.deleteShader(fs);
    return null;
  }
  gl.attachShader(prog, vs);
  gl.attachShader(prog, fs);
  gl.linkProgram(prog);
  gl.deleteShader(vs);
  gl.deleteShader(fs);
  if (!gl.getProgramParameter(prog, gl.LINK_STATUS)) {
    gl.deleteProgram(prog);
    return null;
  }
  return prog;
}

function isWebGL2Context(gl) {
  return Boolean(
    gl
    && typeof WebGL2RenderingContext !== 'undefined'
    && gl instanceof WebGL2RenderingContext,
  );
}

export function createWebGLFloodRenderer({ id = 'arus-webgl-flood' } = {}) {
  let mapRef = null;
  let glRef = null;
  let canvasRef = null;
  let supported = typeof WebGL2RenderingContext !== 'undefined';
  let attached = false;
  let contextLost = false;
  let visible = true;
  let mode = FLOOD_MODE.depth;
  let minDepth = 0.08;
  let durationS = 360.0;
  let opacity = 0.95;
  let swipeX = 1.0;

  let program = null;
  let vao = null;
  let vbo = null;
  let uniforms = null;

  /** @type {Map<string, any>} */
  const slots = new Map();

  function triggerRepaint() {
    if (mapRef && typeof mapRef.triggerRepaint === 'function') {
      mapRef.triggerRepaint();
    }
  }

  function destroySlotTextures(gl, slot) {
    if (!gl || !slot) return;
    if (slot.fieldTex) {
      gl.deleteTexture(slot.fieldTex);
      slot.fieldTex = null;
    }
    if (slot.maskTex) {
      gl.deleteTexture(slot.maskTex);
      slot.maskTex = null;
    }
    slot.texCols = 0;
    slot.texRows = 0;
    slot.dirty = true;
  }

  function destroyGlResources(gl) {
    if (!gl) return;
    for (const slot of slots.values()) {
      destroySlotTextures(gl, slot);
    }
    if (vbo) {
      gl.deleteBuffer(vbo);
      vbo = null;
    }
    if (vao) {
      gl.deleteVertexArray(vao);
      vao = null;
    }
    if (program) {
      gl.deleteProgram(program);
      program = null;
    }
    uniforms = null;
  }

  function initGlResources(gl) {
    if (!isWebGL2Context(gl)) {
      supported = false;
      return false;
    }
    const prevVao = gl.getParameter(gl.VERTEX_ARRAY_BINDING);
    const prevArrayBuf = gl.getParameter(gl.ARRAY_BUFFER_BINDING);
    try {
      program = createProgram(gl);
      if (!program) {
        supported = false;
        return false;
      }
      uniforms = {
        matrix: gl.getUniformLocation(program, 'u_matrix'),
        mercBounds: gl.getUniformLocation(program, 'u_merc_bounds'),
        latBounds: gl.getUniformLocation(program, 'u_lat_bounds'),
        gridSize: gl.getUniformLocation(program, 'u_grid_size'),
        rowOriginNorth: gl.getUniformLocation(program, 'u_row_origin_north'),
        mode: gl.getUniformLocation(program, 'u_mode'),
        minDepth: gl.getUniformLocation(program, 'u_min_depth'),
        durationS: gl.getUniformLocation(program, 'u_duration_s'),
        opacity: gl.getUniformLocation(program, 'u_opacity'),
        swipeX: gl.getUniformLocation(program, 'u_swipe_x'),
        canvasWidth: gl.getUniformLocation(program, 'u_canvas_width'),
        field: gl.getUniformLocation(program, 'u_field'),
        mask: gl.getUniformLocation(program, 'u_mask'),
      };

      vao = gl.createVertexArray();
      vbo = gl.createBuffer();
      if (!vao || !vbo) {
        destroyGlResources(gl);
        supported = false;
        return false;
      }
      gl.bindVertexArray(vao);
      gl.bindBuffer(gl.ARRAY_BUFFER, vbo);
      const quad = new Float32Array([
        0.0, 0.0,
        1.0, 0.0,
        0.0, 1.0,
        1.0, 1.0,
      ]);
      gl.bufferData(gl.ARRAY_BUFFER, quad, gl.STATIC_DRAW);
      gl.enableVertexAttribArray(0);
      gl.vertexAttribPointer(0, 2, gl.FLOAT, false, 0, 0);
      supported = true;
      return true;
    } finally {
      gl.bindVertexArray(prevVao);
      gl.bindBuffer(gl.ARRAY_BUFFER, prevArrayBuf);
    }
  }

  function uploadSlotTextures(gl, slot) {
    if (!gl || !slot || !slot.field || !slot.mask) return false;
    const cols = slot.cols;
    const rows = slot.rows;
    if (!(cols > 0 && rows > 0)) return false;

    const prevAlign = gl.getParameter(gl.UNPACK_ALIGNMENT);
    const prevFlipY = gl.getParameter(gl.UNPACK_FLIP_Y_WEBGL);
    try {
      gl.pixelStorei(gl.UNPACK_ALIGNMENT, 1);
      gl.pixelStorei(gl.UNPACK_FLIP_Y_WEBGL, 0);

      const sameDims = slot.fieldTex && slot.maskTex && slot.texCols === cols && slot.texRows === rows;

      gl.activeTexture(gl.TEXTURE0);
      if (!slot.fieldTex) {
        slot.fieldTex = gl.createTexture();
      }
      gl.bindTexture(gl.TEXTURE_2D, slot.fieldTex);
      if (sameDims) {
        gl.texSubImage2D(gl.TEXTURE_2D, 0, 0, 0, cols, rows, gl.RED, gl.FLOAT, slot.field);
      } else {
        gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, gl.NEAREST);
        gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MAG_FILTER, gl.NEAREST);
        gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_S, gl.CLAMP_TO_EDGE);
        gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_T, gl.CLAMP_TO_EDGE);
        gl.texImage2D(gl.TEXTURE_2D, 0, gl.R32F, cols, rows, 0, gl.RED, gl.FLOAT, slot.field);
      }

      gl.activeTexture(gl.TEXTURE1);
      if (!slot.maskTex) {
        slot.maskTex = gl.createTexture();
      }
      gl.bindTexture(gl.TEXTURE_2D, slot.maskTex);
      if (sameDims) {
        gl.texSubImage2D(gl.TEXTURE_2D, 0, 0, 0, cols, rows, gl.RED, gl.UNSIGNED_BYTE, slot.mask);
      } else {
        gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, gl.NEAREST);
        gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MAG_FILTER, gl.NEAREST);
        gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_S, gl.CLAMP_TO_EDGE);
        gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_T, gl.CLAMP_TO_EDGE);
        gl.texImage2D(gl.TEXTURE_2D, 0, gl.R8, cols, rows, 0, gl.RED, gl.UNSIGNED_BYTE, slot.mask);
      }

      slot.texCols = cols;
      slot.texRows = rows;
      slot.dirty = false;
      return true;
    } finally {
      gl.pixelStorei(gl.UNPACK_ALIGNMENT, prevAlign);
      gl.pixelStorei(gl.UNPACK_FLIP_Y_WEBGL, prevFlipY);
    }
  }

  function handleContextLost() {
    contextLost = true;
    for (const slot of slots.values()) {
      slot.fieldTex = null;
      slot.maskTex = null;
      slot.texCols = 0;
      slot.texRows = 0;
      slot.dirty = true;
    }
    program = null;
    vao = null;
    vbo = null;
    uniforms = null;
  }

  function handleContextRestored() {
    contextLost = false;
    if (glRef && initGlResources(glRef)) {
      triggerRepaint();
    }
  }

  const layer = {
    id,
    type: 'custom',
    renderingMode: '2d',

    onAdd(map, gl) {
      mapRef = map;
      glRef = gl;
      attached = true;
      contextLost = false;
      if (!initGlResources(gl)) {
        return;
      }
      canvasRef = typeof map?.getCanvas === 'function' ? map.getCanvas() : null;
      if (canvasRef && typeof canvasRef.addEventListener === 'function') {
        canvasRef.addEventListener('webglcontextlost', handleContextLost, false);
        canvasRef.addEventListener('webglcontextrestored', handleContextRestored, false);
      }
      for (const slot of slots.values()) {
        slot.dirty = true;
      }
      triggerRepaint();
    },

    onRemove(_map, gl) {
      if (canvasRef && typeof canvasRef.removeEventListener === 'function') {
        canvasRef.removeEventListener('webglcontextlost', handleContextLost, false);
        canvasRef.removeEventListener('webglcontextrestored', handleContextRestored, false);
      }
      destroyGlResources(gl || glRef);
      canvasRef = null;
      glRef = null;
      mapRef = null;
      attached = false;
    },

    render(gl, options) {
      if (!supported || contextLost || !visible || !program || !vao || !uniforms || slots.size === 0) {
        return;
      }
      const matrix = options?.defaultProjectionData?.mainMatrix ?? options;
      if (!matrix) return;

      const zoom = typeof mapRef?.getZoom === 'function' ? mapRef.getZoom() : 10.0;
      const viewBounds = typeof mapRef?.getBounds === 'function' ? mapRef.getBounds() : null;
      const sorted = sortSlotsCoarseToFine(slots.values());

      const drawable = [];
      for (const slot of sorted) {
        if (slot.visible === false || !slot.field || !slot.mask) continue;
        const minZoom = Number.isFinite(slot.minZoom)
          ? slot.minZoom
          : (slot.tier === 'urban-2d' ? 9.5 : -Infinity);
        if (zoom < minZoom) continue;
        if (!boundsIntersect(slot.bounds, viewBounds)) continue;
        drawable.push(slot);
      }
      if (drawable.length === 0) return;

      const prevProgram = gl.getParameter(gl.CURRENT_PROGRAM);
      const prevVao = gl.getParameter(gl.VERTEX_ARRAY_BINDING);
      const prevActiveTex = gl.getParameter(gl.ACTIVE_TEXTURE);
      gl.activeTexture(gl.TEXTURE0);
      const prevTex0 = gl.getParameter(gl.TEXTURE_BINDING_2D);
      gl.activeTexture(gl.TEXTURE1);
      const prevTex1 = gl.getParameter(gl.TEXTURE_BINDING_2D);
      const prevBlend = gl.isEnabled(gl.BLEND);
      const prevBlendSrcRgb = gl.getParameter(gl.BLEND_SRC_RGB);
      const prevBlendDstRgb = gl.getParameter(gl.BLEND_DST_RGB);
      const prevBlendSrcAlpha = gl.getParameter(gl.BLEND_SRC_ALPHA);
      const prevBlendDstAlpha = gl.getParameter(gl.BLEND_DST_ALPHA);
      const prevDepthTest = gl.isEnabled(gl.DEPTH_TEST);
      const prevCullFace = gl.isEnabled(gl.CULL_FACE);

      try {
        gl.useProgram(program);
        gl.bindVertexArray(vao);
        gl.enable(gl.BLEND);
        gl.blendFunc(gl.ONE, gl.ONE_MINUS_SRC_ALPHA);
        gl.disable(gl.DEPTH_TEST);
        gl.disable(gl.CULL_FACE);

        gl.uniformMatrix4fv(uniforms.matrix, false, matrix);
        gl.uniform1i(uniforms.field, 0);
        gl.uniform1i(uniforms.mask, 1);
        gl.uniform1f(uniforms.canvasWidth, Math.max(1.0, Number(gl.drawingBufferWidth) || 1.0));

        for (const slot of drawable) {
          if (slot.dirty || !slot.fieldTex || !slot.maskTex) {
            if (!uploadSlotTextures(gl, slot)) continue;
          }

          const slotMode = slot.mode !== undefined ? modeToIndex(slot.mode) : mode;
          const slotMinDepth = Number.isFinite(slot.minDepth) ? slot.minDepth : minDepth;
          const slotDurationS = Number.isFinite(slot.durationS) ? slot.durationS : durationS;
          const slotBaseOpacity = Number.isFinite(slot.opacity) ? slot.opacity : opacity;
          const slotOpacity = computeZoomOpacity(slotBaseOpacity, zoom);
          const slotSwipeX = Number.isFinite(slot.swipeX) ? slot.swipeX : swipeX;

          const [west, south, east, north] = slot.bounds;
          gl.uniform4f(
            uniforms.mercBounds,
            lngToMercX(west),
            latToMercY(north),
            lngToMercX(east),
            latToMercY(south),
          );
          gl.uniform2f(uniforms.latBounds, south, north);
          gl.uniform2f(uniforms.gridSize, slot.cols, slot.rows);
          gl.uniform1f(uniforms.rowOriginNorth, slot.rowOrientation === 'north-up' ? 1.0 : 0.0);
          gl.uniform1i(uniforms.mode, slotMode);
          gl.uniform1f(uniforms.minDepth, slotMinDepth);
          gl.uniform1f(uniforms.durationS, Math.max(1.0, slotDurationS));
          gl.uniform1f(uniforms.opacity, slotOpacity);
          gl.uniform1f(uniforms.swipeX, Math.max(0.0, Math.min(1.0, slotSwipeX)));

          gl.activeTexture(gl.TEXTURE0);
          gl.bindTexture(gl.TEXTURE_2D, slot.fieldTex);
          gl.activeTexture(gl.TEXTURE1);
          gl.bindTexture(gl.TEXTURE_2D, slot.maskTex);

          gl.drawArrays(gl.TRIANGLE_STRIP, 0, 4);
        }
      } finally {
        gl.activeTexture(gl.TEXTURE0);
        gl.bindTexture(gl.TEXTURE_2D, prevTex0);
        gl.activeTexture(gl.TEXTURE1);
        gl.bindTexture(gl.TEXTURE_2D, prevTex1);
        gl.activeTexture(prevActiveTex);
        gl.bindVertexArray(prevVao);
        gl.useProgram(prevProgram);
        gl.blendFuncSeparate(prevBlendSrcRgb, prevBlendDstRgb, prevBlendSrcAlpha, prevBlendDstAlpha);
        if (prevBlend) gl.enable(gl.BLEND);
        else gl.disable(gl.BLEND);
        if (prevDepthTest) gl.enable(gl.DEPTH_TEST);
        else gl.disable(gl.DEPTH_TEST);
        if (prevCullFace) gl.enable(gl.CULL_FACE);
        else gl.disable(gl.CULL_FACE);
      }
    },
  };

  function ensureAttached(map, beforeId) {
    if (!map || !supported) return false;
    if (typeof map.getStyle === 'function' && !map.getStyle()) return false;
    if (typeof map.getLayer === 'function' && map.getLayer(id)) {
      attached = true;
      mapRef = map;
      return supported;
    }
    try {
      const targetBefore = beforeId && typeof map.getLayer === 'function' && map.getLayer(beforeId)
        ? beforeId
        : undefined;
      map.addLayer(layer, targetBefore);
      return supported && attached;
    } catch (_) {
      return false;
    }
  }

  function detach(map) {
    const target = map || mapRef;
    if (target && typeof target.getLayer === 'function' && target.getLayer(id)) {
      try {
        target.removeLayer(id);
      } catch (_) {}
    }
    attached = false;
  }

  function setSlot(slotId, input) {
    if (!slotId || !input) return false;
    const cols = Math.floor(Number(input.cols) || 0);
    const rows = Math.floor(Number(input.rows) || 0);
    const bounds = input.bounds;
    if (!(cols > 0 && rows > 0) || !Array.isArray(bounds) || bounds.length < 4) {
      return false;
    }
    const n = cols * rows;
    const field = input.field instanceof Float32Array
      ? input.field
      : Float32Array.from(input.field || []);
    if (field.length !== n) return false;

    let mask;
    if (input.mask instanceof Uint8Array && input.mask.length === n) {
      mask = input.mask;
    } else if (input.mask && input.mask.length === n) {
      mask = new Uint8Array(n);
      for (let i = 0; i < n; i++) mask[i] = input.mask[i] ? 255 : 0;
    } else {
      mask = new Uint8Array(n);
      mask.fill(255);
    }

    const existing = slots.get(slotId);
    const slot = existing || {
      id: slotId,
      fieldTex: null,
      maskTex: null,
      texCols: 0,
      texRows: 0,
    };
    slot.cols = cols;
    slot.rows = rows;
    slot.bounds = [Number(bounds[0]), Number(bounds[1]), Number(bounds[2]), Number(bounds[3])];
    slot.field = field;
    slot.mask = mask;
    slot.dxM = Number.isFinite(Number(input.dxM)) ? Number(input.dxM) : 30.0;
    slot.tier = typeof input.tier === 'string' ? input.tier : null;
    slot.minZoom = Number.isFinite(Number(input.minZoom)) ? Number(input.minZoom) : undefined;
    slot.rowOrientation = input.rowOrientation === 'north-up' ? 'north-up' : 'south-up';
    slot.visible = input.visible !== false;
    slot.mode = input.mode;
    slot.minDepth = input.minDepth;
    slot.durationS = input.durationS;
    slot.opacity = input.opacity;
    slot.swipeX = input.swipeX;
    slot.dirty = true;
    slots.set(slotId, slot);
    triggerRepaint();
    return true;
  }

  function removeSlot(slotId) {
    const existing = slots.get(slotId);
    if (!existing) return false;
    destroySlotTextures(glRef, existing);
    slots.delete(slotId);
    triggerRepaint();
    return true;
  }

  function clearSlots() {
    if (slots.size === 0) return;
    for (const slot of slots.values()) {
      destroySlotTextures(glRef, slot);
    }
    slots.clear();
    triggerRepaint();
  }

  function setMode(nextMode) {
    mode = modeToIndex(nextMode);
    triggerRepaint();
  }

  function setMinDepth(nextMinDepth) {
    if (Number.isFinite(Number(nextMinDepth))) {
      minDepth = Math.max(0.0, Number(nextMinDepth));
      triggerRepaint();
    }
  }

  function setDuration(nextDurationS) {
    if (Number.isFinite(Number(nextDurationS)) && Number(nextDurationS) > 0) {
      durationS = Number(nextDurationS);
      triggerRepaint();
    }
  }

  function setOpacity(nextOpacity) {
    if (Number.isFinite(Number(nextOpacity))) {
      opacity = Math.max(0.0, Math.min(1.0, Number(nextOpacity)));
      triggerRepaint();
    }
  }

  function setSwipeX(nextSwipeX) {
    if (Number.isFinite(Number(nextSwipeX))) {
      swipeX = Math.max(0.0, Math.min(1.0, Number(nextSwipeX)));
      triggerRepaint();
    }
  }

  function setVisible(nextVisible) {
    visible = Boolean(nextVisible);
    triggerRepaint();
  }

  function isSupported() {
    return supported;
  }

  function isAttached() {
    return attached;
  }

  function getState() {
    return {
      id,
      supported,
      attached,
      contextLost,
      visible,
      mode,
      minDepth,
      durationS,
      opacity,
      swipeX,
      slotIds: Array.from(slots.keys()),
    };
  }

  return {
    id,
    layer,
    isSupported,
    isAttached,
    ensureAttached,
    detach,
    setSlot,
    removeSlot,
    clearSlots,
    setMode,
    setMinDepth,
    setDuration,
    setOpacity,
    setSwipeX,
    setVisible,
    getState,
  };
}
