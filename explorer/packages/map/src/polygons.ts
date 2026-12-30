// Cells: one mesh of triangles in the GPU, and a texture with the color of each cell.

import type { GridMesh } from '@gulfo/client';
import type { FrameState } from 'ol/Map.js';
import Layer from 'ol/layer/Layer.js';

const WIDTH = 2048;

const VERTEX = `#version 300 es
layout(location = 0) in vec2 place;
layout(location = 1) in uint cell;
uniform vec4 frame; // scale, then offset
uniform sampler2D colors;
flat out vec4 color;
void main() {
  int i = int(cell);
  color = texelFetch(colors, ivec2(i % ${WIDTH}, i / ${WIDTH}), 0);
  gl_Position = vec4(place * frame.xy + frame.zw, 0, 1);
}`;
const FRAGMENT = `#version 300 es
precision mediump float;
flat in vec4 color;
uniform vec4 line;
out vec4 result;
void main() {
  if (line.a > 0.0) {
    result = vec4(line.rgb * line.a, line.a);
  } else {
    if (color.a == 0.0) discard;
    result = vec4(color.rgb * color.a, color.a);
  }
}`;

interface Uploaded {
  vao: WebGLVertexArrayObject;
  buffers: WebGLBuffer[];
  triangles: number;
  origin: [number, number];
  cells: number;
  edges?: { vao: WebGLVertexArrayObject; count: number };
}

/** The GPU's part of meshes, drawn one at a time. */
export class CellLayer extends Layer {
  private canvas = document.createElement('canvas');
  private gl: WebGL2RenderingContext;
  private program: WebGLProgram;
  private texture: WebGLTexture;
  private frame: WebGLUniformLocation;
  private line: WebGLUniformLocation;
  private meshes = new Map<GridMesh, Uploaded>();
  private shown: GridMesh | undefined;
  private outline: [number, number, number, number] = [0, 0, 0, 0];

  /** `lost` is called when the browser took the GPU's memory away and gives it back empty. */
  constructor(lost: () => void) {
    super({});
    this.canvas.className = 'ol-layer gulfo-cells';
    this.canvas.style.cssText = 'position:absolute;left:0;top:0';
    const gl = this.canvas.getContext('webgl2', { antialias: true, premultipliedAlpha: true, preserveDrawingBuffer: true });
    if (!gl) throw new Error("This browser has no WebGL 2, which drawing polygons needs.");
    this.gl = gl;
    [this.program, this.texture, this.frame, this.line] = this.setUp();
    this.canvas.addEventListener('webglcontextlost', (e) => e.preventDefault());
    this.canvas.addEventListener('webglcontextrestored', () => {
      this.meshes.clear();
      this.shown = undefined;
      [this.program, this.texture, this.frame, this.line] = this.setUp();
      lost();
    });
  }

  private setUp(): [WebGLProgram, WebGLTexture, WebGLUniformLocation, WebGLUniformLocation] {
    const { gl } = this;
    const program = gl.createProgram();
    for (const [type, text] of [
      [gl.VERTEX_SHADER, VERTEX],
      [gl.FRAGMENT_SHADER, FRAGMENT],
    ] as const) {
      const s = gl.createShader(type)!;
      gl.shaderSource(s, text);
      gl.compileShader(s);
      gl.attachShader(program, s);
    }
    gl.linkProgram(program);
    if (!gl.getProgramParameter(program, gl.LINK_STATUS) && !gl.isContextLost()) {
      throw new Error(`The polygon shader failed: ${gl.getProgramInfoLog(program)}`);
    }
    const texture = gl.createTexture();
    gl.bindTexture(gl.TEXTURE_2D, texture);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, gl.NEAREST);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MAG_FILTER, gl.NEAREST);
    gl.enable(gl.BLEND);
    gl.blendFunc(gl.ONE, gl.ONE_MINUS_SRC_ALPHA);
    return [program, texture, gl.getUniformLocation(program, 'frame')!, gl.getUniformLocation(program, 'line')!];
  }

  has(mesh: GridMesh): boolean {
    return this.meshes.has(mesh);
  }

  /** Give the GPU a mesh, which then needs no memory of its own. */
  upload(mesh: GridMesh) {
    if (this.meshes.has(mesh)) return;
    const { gl } = this;
    const vao = gl.createVertexArray();
    gl.bindVertexArray(vao);
    const buffers = [gl.createBuffer(), gl.createBuffer(), gl.createBuffer()];
    gl.bindBuffer(gl.ARRAY_BUFFER, buffers[0]!);
    gl.bufferData(gl.ARRAY_BUFFER, mesh.xy, gl.STATIC_DRAW);
    gl.enableVertexAttribArray(0);
    gl.vertexAttribPointer(0, 2, gl.FLOAT, false, 0, 0);
    gl.bindBuffer(gl.ARRAY_BUFFER, buffers[1]!);
    gl.bufferData(gl.ARRAY_BUFFER, mesh.cell, gl.STATIC_DRAW);
    gl.enableVertexAttribArray(1);
    gl.vertexAttribIPointer(1, 1, gl.UNSIGNED_INT, 0, 0);
    gl.bindBuffer(gl.ELEMENT_ARRAY_BUFFER, buffers[2]!);
    gl.bufferData(gl.ELEMENT_ARRAY_BUFFER, mesh.triangles, gl.STATIC_DRAW);
    gl.bindVertexArray(null);
    this.meshes.set(mesh, { vao, buffers, triangles: mesh.triangles.length, origin: mesh.origin, cells: mesh.cells });
    mesh.drop();
  }

  /** Give the GPU the edges of a mesh that it has. */
  addEdges(mesh: GridMesh, edges: Uint32Array) {
    const m = this.meshes.get(mesh);
    if (!m || m.edges) return;
    const { gl } = this;
    const vao = gl.createVertexArray();
    const index = gl.createBuffer();
    gl.bindVertexArray(vao);
    gl.bindBuffer(gl.ARRAY_BUFFER, m.buffers[0]!);
    gl.enableVertexAttribArray(0);
    gl.vertexAttribPointer(0, 2, gl.FLOAT, false, 0, 0);
    // lines don't use it, but the shader's integer attribute has to have integers
    gl.bindBuffer(gl.ARRAY_BUFFER, m.buffers[1]!);
    gl.enableVertexAttribArray(1);
    gl.vertexAttribIPointer(1, 1, gl.UNSIGNED_INT, 0, 0);
    gl.bindBuffer(gl.ELEMENT_ARRAY_BUFFER, index);
    gl.bufferData(gl.ELEMENT_ARRAY_BUFFER, edges, gl.STATIC_DRAW);
    gl.bindVertexArray(null);
    m.buffers.push(index);
    m.edges = { vao, count: edges.length };
    this.changed();
  }

  hasEdges(mesh: GridMesh): boolean {
    return this.meshes.get(mesh)?.edges !== undefined;
  }

  /** Draw a mesh that has been uploaded, its cells in `colors`; nothing without a mesh. */
  show(mesh: GridMesh | undefined, colors?: Uint8Array) {
    this.shown = mesh;
    if (mesh && colors) {
      const { gl } = this;
      const rows = Math.max(1, Math.ceil(mesh.cells / WIDTH));
      const all = new Uint8Array(WIDTH * rows * 4);
      all.set(colors);
      gl.bindTexture(gl.TEXTURE_2D, this.texture);
      gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, WIDTH, rows, 0, gl.RGBA, gl.UNSIGNED_BYTE, all);
    }
    this.changed();
  }

  /** The color of the cells' edges, from 0 to 1; clear for none. */
  setOutline(color: [number, number, number, number]) {
    this.outline = color;
    this.changed();
  }

  forget(mesh: GridMesh) {
    const m = this.meshes.get(mesh);
    if (!m) return;
    if (this.shown === mesh) this.shown = undefined;
    for (const b of m.buffers) this.gl.deleteBuffer(b);
    this.gl.deleteVertexArray(m.vao);
    if (m.edges) this.gl.deleteVertexArray(m.edges.vao);
    this.meshes.delete(mesh);
  }

  override render(frameState: FrameState | null): HTMLElement | null {
    if (!frameState) return null;
    const { gl, canvas } = this;
    const { size, pixelRatio, viewState } = frameState;
    const [w, h] = [Math.round(size[0]! * pixelRatio), Math.round(size[1]! * pixelRatio)];
    if (canvas.width !== w || canvas.height !== h) {
      canvas.width = w;
      canvas.height = h;
      canvas.style.width = `${size[0]}px`;
      canvas.style.height = `${size[1]}px`;
    }
    canvas.style.opacity = String(this.getOpacity());
    gl.viewport(0, 0, w, h);
    gl.clearColor(0, 0, 0, 0);
    gl.clear(gl.COLOR_BUFFER_BIT);
    const m = this.shown && this.meshes.get(this.shown);
    if (!m) return canvas;
    const { center, resolution } = viewState;
    const [sx, sy] = [2 / (size[0]! * resolution), 2 / (size[1]! * resolution)];
    gl.useProgram(this.program);
    gl.bindTexture(gl.TEXTURE_2D, this.texture);
    gl.uniform4f(this.frame, sx, sy, (m.origin[0] - center[0]!) * sx, (m.origin[1] - center[1]!) * sy);
    gl.uniform4f(this.line, 0, 0, 0, 0);
    gl.bindVertexArray(m.vao);
    gl.drawElements(gl.TRIANGLES, m.triangles, gl.UNSIGNED_INT, 0);
    if (m.edges && this.outline[3] > 0) {
      gl.uniform4f(this.line, ...this.outline);
      gl.bindVertexArray(m.edges.vao);
      gl.drawElements(gl.LINES, m.edges.count, gl.UNSIGNED_INT, 0);
    }
    gl.bindVertexArray(null);
    return canvas;
  }

  protected override disposeInternal() {
    for (const m of [...this.meshes.keys()]) this.forget(m);
    this.gl.getExtension('WEBGL_lose_context')?.loseContext();
    super.disposeInternal();
  }
}
