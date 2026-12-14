// WebGL2 renderer for the viewer (P3-T3): the <video> as a texture, the .cube as an RGB16F
// 3D texture read with texelFetch and **tetrahedral** interpolation in the shader (same as
// the ffmpeg `lut3d=interp=tetrahedral` reference; hardware trilinear differs visibly on
// the 33-point D-Log LUT).
//
// No range expansion: the browser has already turned limited-range YUV into full-range RGB
// (P0-T5). After the LUT: optional exposure offset, false colour / zebra, then a TPDF
// dither of ±1 LSB to hide 8-bit banding.
import type { Cube } from "./cube";

const VERT = `#version 300 es
in vec2 aPos;
out vec2 vUv;
void main() {
  vUv = vec2((aPos.x + 1.0) * 0.5, 1.0 - (aPos.y + 1.0) * 0.5);
  gl_Position = vec4(aPos, 0.0, 1.0);
}`;

const FRAG = `#version 300 es
precision highp float;
precision highp sampler3D;
in vec2 vUv;
out vec4 outColor;
uniform sampler2D uVideo;
uniform sampler3D uLut;
uniform float uLutSize;
uniform bool uLutOn;
uniform float uExposure;   // stops, applied in display-linear light
uniform int uScope;        // 0 none, 1 false colour, 2 zebra
uniform bool uDither;
uniform float uFrame;

vec3 at(ivec3 i) { return texelFetch(uLut, i, 0).rgb; }

vec3 lutTetra(vec3 c) {
  float n = uLutSize - 1.0;
  vec3 p = clamp(c, 0.0, 1.0) * n;
  vec3 b = min(floor(p), vec3(n - 1.0));
  vec3 f = p - b;
  ivec3 i = ivec3(b);
  vec3 c000 = at(i);
  vec3 c111 = at(i + ivec3(1, 1, 1));
  vec3 r;
  if (f.r > f.g) {
    if (f.g > f.b) {
      r = (1.0 - f.r) * c000 + (f.r - f.g) * at(i + ivec3(1, 0, 0)) + (f.g - f.b) * at(i + ivec3(1, 1, 0)) + f.b * c111;
    } else if (f.r > f.b) {
      r = (1.0 - f.r) * c000 + (f.r - f.b) * at(i + ivec3(1, 0, 0)) + (f.b - f.g) * at(i + ivec3(1, 0, 1)) + f.g * c111;
    } else {
      r = (1.0 - f.b) * c000 + (f.b - f.r) * at(i + ivec3(0, 0, 1)) + (f.r - f.g) * at(i + ivec3(1, 0, 1)) + f.g * c111;
    }
  } else {
    if (f.b > f.g) {
      r = (1.0 - f.b) * c000 + (f.b - f.g) * at(i + ivec3(0, 0, 1)) + (f.g - f.r) * at(i + ivec3(0, 1, 1)) + f.r * c111;
    } else if (f.b > f.r) {
      r = (1.0 - f.g) * c000 + (f.g - f.b) * at(i + ivec3(0, 1, 0)) + (f.b - f.r) * at(i + ivec3(0, 1, 1)) + f.r * c111;
    } else {
      r = (1.0 - f.g) * c000 + (f.g - f.r) * at(i + ivec3(0, 1, 0)) + (f.r - f.b) * at(i + ivec3(1, 1, 0)) + f.b * c111;
    }
  }
  return r;
}

float hash(vec2 p) {
  vec3 p3 = fract(vec3(p.xyx) * 0.1031);
  p3 += dot(p3, p3.yzx + 33.33);
  return fract((p3.x + p3.y) * p3.z);
}

vec3 falseColour(float y) {
  if (y < 0.02) return vec3(0.45, 0.0, 0.6);
  if (y < 0.10) return vec3(0.0, 0.25, 0.9);
  if (y > 0.97) return vec3(1.0, 0.0, 0.0);
  if (y > 0.90) return vec3(1.0, 0.9, 0.0);
  if (y > 0.40 && y < 0.48) return vec3(0.1, 0.8, 0.2);   // ~18% grey band
  if (y > 0.65 && y < 0.72) return vec3(1.0, 0.6, 0.7);   // skin highlight band
  return vec3(y);
}

void main() {
  vec3 c = texture(uVideo, vUv).rgb;
  if (uLutOn) c = lutTetra(c);
  if (uExposure != 0.0) {
    vec3 lin = pow(max(c, 0.0), vec3(2.4)) * exp2(uExposure);
    c = pow(lin, vec3(1.0 / 2.4));
  }
  float y = dot(clamp(c, 0.0, 1.0), vec3(0.2126, 0.7152, 0.0722));
  if (uScope == 1) {
    c = falseColour(y);
  } else if (uScope == 2 && y > 0.95) {
    float stripe = step(0.5, fract((gl_FragCoord.x + gl_FragCoord.y + uFrame * 2.0) / 12.0));
    c = mix(c, vec3(stripe), 0.7);
  }
  if (uDither) {
    vec2 s = gl_FragCoord.xy + fract(uFrame * 0.618) * 97.0;
    float d = hash(s) + hash(s + 17.13) - 1.0;   // TPDF in [-1, 1]
    c += d / 255.0;
  }
  outColor = vec4(clamp(c, 0.0, 1.0), 1.0);
}`;

export interface RenderOptions {
  lutOn: boolean;
  exposure: number;
  scope: "none" | "falseColour" | "zebra";
  dither: boolean;
}

export class LutRenderer {
  private gl: WebGL2RenderingContext;
  private prog: WebGLProgram;
  private videoTex: WebGLTexture;
  private lutTex: WebGLTexture;
  private lutSize = 0;
  private frame = 0;
  private u: Record<string, WebGLUniformLocation | null> = {};

  constructor(readonly canvas: HTMLCanvasElement) {
    const gl = canvas.getContext("webgl2", {
      antialias: false,
      premultipliedAlpha: false,
      preserveDrawingBuffer: false,
    });
    if (!gl) throw new Error("WebGL2 is not available");
    this.gl = gl;
    this.prog = link(gl, VERT, FRAG);
    gl.useProgram(this.prog);
    for (const n of [
      "uVideo",
      "uLut",
      "uLutSize",
      "uLutOn",
      "uExposure",
      "uScope",
      "uDither",
      "uFrame",
    ]) {
      this.u[n] = gl.getUniformLocation(this.prog, n);
    }
    const buf = gl.createBuffer();
    gl.bindBuffer(gl.ARRAY_BUFFER, buf);
    gl.bufferData(gl.ARRAY_BUFFER, new Float32Array([-1, -1, 1, -1, -1, 1, 1, 1]), gl.STATIC_DRAW);
    const loc = gl.getAttribLocation(this.prog, "aPos");
    gl.enableVertexAttribArray(loc);
    gl.vertexAttribPointer(loc, 2, gl.FLOAT, false, 0, 0);

    this.videoTex = gl.createTexture()!;
    gl.activeTexture(gl.TEXTURE0);
    gl.bindTexture(gl.TEXTURE_2D, this.videoTex);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, gl.LINEAR);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MAG_FILTER, gl.LINEAR);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_S, gl.CLAMP_TO_EDGE);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_T, gl.CLAMP_TO_EDGE);

    this.lutTex = gl.createTexture()!;
    gl.activeTexture(gl.TEXTURE1);
    gl.bindTexture(gl.TEXTURE_3D, this.lutTex);
    gl.texParameteri(gl.TEXTURE_3D, gl.TEXTURE_MIN_FILTER, gl.NEAREST);
    gl.texParameteri(gl.TEXTURE_3D, gl.TEXTURE_MAG_FILTER, gl.NEAREST);
    for (const w of [gl.TEXTURE_WRAP_S, gl.TEXTURE_WRAP_T, gl.TEXTURE_WRAP_R]) {
      gl.texParameteri(gl.TEXTURE_3D, w, gl.CLAMP_TO_EDGE);
    }
    gl.uniform1i(this.u.uVideo!, 0);
    gl.uniform1i(this.u.uLut!, 1);
    // A 2-point identity LUT until a real one is set.
    this.setLut({
      size: 2,
      title: "identity",
      data: new Float32Array([
        0, 0, 0, 1, 0, 0, 0, 1, 0, 1, 1, 0, 0, 0, 1, 1, 0, 1, 0, 1, 1, 1, 1, 1,
      ]),
    });
  }

  get hasLut(): boolean {
    return this.lutSize > 2;
  }

  setLut(cube: Cube): void {
    const gl = this.gl;
    gl.activeTexture(gl.TEXTURE1);
    gl.bindTexture(gl.TEXTURE_3D, this.lutTex);
    gl.pixelStorei(gl.UNPACK_ALIGNMENT, 1);
    gl.texImage3D(
      gl.TEXTURE_3D,
      0,
      gl.RGB16F,
      cube.size,
      cube.size,
      cube.size,
      0,
      gl.RGB,
      gl.FLOAT,
      cube.data,
    );
    this.lutSize = cube.size;
  }

  /** Upload the current video frame and draw it. Returns false if no frame is ready. */
  draw(video: HTMLVideoElement, o: RenderOptions): boolean {
    const gl = this.gl;
    const w = video.videoWidth;
    const h = video.videoHeight;
    if (!w || !h || video.readyState < 2) return false;
    if (this.canvas.width !== w || this.canvas.height !== h) {
      this.canvas.width = w;
      this.canvas.height = h;
    }
    gl.viewport(0, 0, w, h);
    gl.activeTexture(gl.TEXTURE0);
    gl.bindTexture(gl.TEXTURE_2D, this.videoTex);
    gl.pixelStorei(gl.UNPACK_FLIP_Y_WEBGL, false);
    gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA8, gl.RGBA, gl.UNSIGNED_BYTE, video);
    gl.uniform1f(this.u.uLutSize!, this.lutSize);
    gl.uniform1i(this.u.uLutOn!, o.lutOn ? 1 : 0);
    gl.uniform1f(this.u.uExposure!, o.exposure);
    gl.uniform1i(this.u.uScope!, o.scope === "falseColour" ? 1 : o.scope === "zebra" ? 2 : 0);
    gl.uniform1i(this.u.uDither!, o.dither ? 1 : 0);
    gl.uniform1f(this.u.uFrame!, this.frame++ % 1000);
    gl.drawArrays(gl.TRIANGLE_STRIP, 0, 4);
    return true;
  }

  /** RGBA pixels of what was just drawn, top row first (self-test comparison). */
  readPixels(): Uint8Array {
    const gl = this.gl;
    const { width: w, height: h } = this.canvas;
    const px = new Uint8Array(w * h * 4);
    gl.readPixels(0, 0, w, h, gl.RGBA, gl.UNSIGNED_BYTE, px);
    // GL rows are bottom-up.
    const out = new Uint8Array(px.length);
    const row = w * 4;
    for (let y = 0; y < h; y++) out.set(px.subarray((h - 1 - y) * row, (h - y) * row), y * row);
    return out;
  }

  dispose(): void {
    const gl = this.gl;
    gl.deleteTexture(this.videoTex);
    gl.deleteTexture(this.lutTex);
    gl.deleteProgram(this.prog);
  }
}

function link(gl: WebGL2RenderingContext, vs: string, fs: string): WebGLProgram {
  const sh = (type: number, src: string) => {
    const s = gl.createShader(type)!;
    gl.shaderSource(s, src);
    gl.compileShader(s);
    if (!gl.getShaderParameter(s, gl.COMPILE_STATUS)) {
      throw new Error(`shader: ${gl.getShaderInfoLog(s) ?? "compile failed"}`);
    }
    return s;
  };
  const p = gl.createProgram()!;
  gl.attachShader(p, sh(gl.VERTEX_SHADER, vs));
  gl.attachShader(p, sh(gl.FRAGMENT_SHADER, fs));
  gl.linkProgram(p);
  if (!gl.getProgramParameter(p, gl.LINK_STATUS)) {
    throw new Error(`program: ${gl.getProgramInfoLog(p) ?? "link failed"}`);
  }
  return p;
}
