/** Packed 8-bit sRGB RGBA color channels (`0..=255`). */
export type CanvasRgba = readonly [r: number, g: number, b: number, a: number];

export interface CanvasBinaryStroke {
  readonly width: number;
  readonly color: CanvasRgba;
  readonly lineCap?: "butt" | "round" | "square" | undefined;
  readonly lineJoin?: "miter" | "round" | "bevel" | undefined;
  readonly lineDash?: readonly number[] | undefined;
  readonly lineDashOffset?: number | undefined;
}

export interface CanvasBinaryPaint {
  readonly fill?: CanvasRgba | undefined;
  readonly stroke?: CanvasBinaryStroke | undefined;
}

/** Reusable zero-allocation encoder producing `ZCV1` binary buffers for `CanvasScene.update`. */
export interface CanvasCommandBuffer {
  readonly shapeCount: number;
  reset(): void;
  rect(x: number, y: number, width: number, height: number, paint: CanvasBinaryPaint): void;
  roundedRect(
    x: number,
    y: number,
    width: number,
    height: number,
    radius: number,
    paint: CanvasBinaryPaint,
  ): void;
  circle(x: number, y: number, radius: number, paint: CanvasBinaryPaint): void;
  arc(
    x: number,
    y: number,
    radius: number,
    startAngle: number,
    sweepAngle: number,
    paint: CanvasBinaryPaint,
  ): void;
  /** Returns a `Uint8Array` view over the encoded `ZCV1` bytes (valid until next `reset()` or grow). */
  finish(): Uint8Array;
}

const CAP_CODE = { butt: 0, round: 1, square: 2 } as const;
const JOIN_CODE = { miter: 0, round: 1, bevel: 2 } as const;

class BufferImpl implements CanvasCommandBuffer {
  private bytes: Uint8Array;
  private view: DataView;
  private offset = 8;
  private count = 0;

  constructor(initialCapacity: number) {
    const cap = Math.max(64, initialCapacity | 0);
    this.bytes = new Uint8Array(cap);
    this.view = new DataView(this.bytes.buffer);
    this.writeHeader();
  }

  get shapeCount(): number {
    return this.count;
  }

  private writeHeader(): void {
    this.bytes[0] = 0x5a; // 'Z'
    this.bytes[1] = 0x43; // 'C'
    this.bytes[2] = 0x56; // 'V'
    this.bytes[3] = 0x31; // '1'
    this.view.setUint32(4, 0, true);
  }

  private ensure(extra: number): void {
    const needed = this.offset + extra;
    if (needed <= this.bytes.length) return;
    let nextCap = this.bytes.length * 2;
    while (nextCap < needed) nextCap *= 2;
    const next = new Uint8Array(nextCap);
    next.set(this.bytes.subarray(0, this.offset));
    this.bytes = next;
    this.view = new DataView(this.bytes.buffer);
  }

  private u8(v: number): void {
    this.bytes[this.offset++] = v & 0xff;
  }

  private f32(v: number): void {
    this.view.setFloat32(this.offset, v, true);
    this.offset += 4;
  }

  private writeRgba(color: CanvasRgba): void {
    this.u8(0); // Solid brush kind
    this.u8(color[0]);
    this.u8(color[1]);
    this.u8(color[2]);
    this.u8(color[3]);
  }

  private paintFlags(paint: CanvasBinaryPaint): number {
    let flags = 0;
    if (paint.fill !== undefined) flags |= 0x01;
    if (paint.stroke !== undefined) {
      flags |= 0x02;
      if (paint.stroke.lineDash && paint.stroke.lineDash.length > 0) flags |= 0x04;
      const cap = paint.stroke.lineCap ? CAP_CODE[paint.stroke.lineCap] : 0;
      const join = paint.stroke.lineJoin ? JOIN_CODE[paint.stroke.lineJoin] : 0;
      flags |= (cap & 0x03) << 3;
      flags |= (join & 0x03) << 5;
    }
    return flags;
  }

  private writePaint(paint: CanvasBinaryPaint): void {
    const dashLen = paint.stroke?.lineDash?.length ?? 0;
    this.ensure(16 + (dashLen > 0 ? 5 + dashLen * 4 : 0));
    if (paint.fill !== undefined) {
      this.writeRgba(paint.fill);
    }
    if (paint.stroke !== undefined) {
      this.f32(paint.stroke.width);
      this.writeRgba(paint.stroke.color);
      if (dashLen > 0 && paint.stroke.lineDash) {
        this.f32(paint.stroke.lineDashOffset ?? 0);
        this.u8(dashLen);
        for (let i = 0; i < dashLen; i++) {
          this.f32(paint.stroke.lineDash[i]!);
        }
      }
    }
  }

  reset(): void {
    this.offset = 8;
    this.count = 0;
    this.view.setUint32(4, 0, true);
  }

  rect(x: number, y: number, width: number, height: number, paint: CanvasBinaryPaint): void {
    const fill = paint.fill;
    if (fill !== undefined && paint.stroke === undefined) {
      let o = this.offset;
      if (o + 23 > this.bytes.length) this.ensure(23);
      const b = this.bytes;
      const dv = this.view;
      b[o] = 0;
      b[o + 1] = 1;
      dv.setFloat32(o + 2, x, true);
      dv.setFloat32(o + 6, y, true);
      dv.setFloat32(o + 10, width, true);
      dv.setFloat32(o + 14, height, true);
      b[o + 18] = 0;
      b[o + 19] = fill[0];
      b[o + 20] = fill[1];
      b[o + 21] = fill[2];
      b[o + 22] = fill[3];
      this.offset = o + 23;
      this.count++;
      return;
    }
    this.ensure(18);
    this.u8(0);
    this.u8(this.paintFlags(paint));
    this.f32(x);
    this.f32(y);
    this.f32(width);
    this.f32(height);
    this.writePaint(paint);
    this.count++;
  }

  roundedRect(
    x: number,
    y: number,
    width: number,
    height: number,
    radius: number,
    paint: CanvasBinaryPaint,
  ): void {
    const fill = paint.fill;
    if (fill !== undefined && paint.stroke === undefined) {
      let o = this.offset;
      if (o + 27 > this.bytes.length) this.ensure(27);
      const b = this.bytes;
      const dv = this.view;
      b[o] = 1;
      b[o + 1] = 1;
      dv.setFloat32(o + 2, x, true);
      dv.setFloat32(o + 6, y, true);
      dv.setFloat32(o + 10, width, true);
      dv.setFloat32(o + 14, height, true);
      dv.setFloat32(o + 18, radius, true);
      b[o + 22] = 0;
      b[o + 23] = fill[0];
      b[o + 24] = fill[1];
      b[o + 25] = fill[2];
      b[o + 26] = fill[3];
      this.offset = o + 27;
      this.count++;
      return;
    }
    this.ensure(22);
    this.u8(1);
    this.u8(this.paintFlags(paint));
    this.f32(x);
    this.f32(y);
    this.f32(width);
    this.f32(height);
    this.f32(radius);
    this.writePaint(paint);
    this.count++;
  }

  circle(x: number, y: number, radius: number, paint: CanvasBinaryPaint): void {
    const fill = paint.fill;
    if (fill !== undefined && paint.stroke === undefined) {
      let o = this.offset;
      if (o + 19 > this.bytes.length) this.ensure(19);
      const b = this.bytes;
      const dv = this.view;
      b[o] = 2;
      b[o + 1] = 1;
      dv.setFloat32(o + 2, x, true);
      dv.setFloat32(o + 6, y, true);
      dv.setFloat32(o + 10, radius, true);
      b[o + 14] = 0;
      b[o + 15] = fill[0];
      b[o + 16] = fill[1];
      b[o + 17] = fill[2];
      b[o + 18] = fill[3];
      this.offset = o + 19;
      this.count++;
      return;
    }
    this.ensure(14);
    this.u8(2);
    this.u8(this.paintFlags(paint));
    this.f32(x);
    this.f32(y);
    this.f32(radius);
    this.writePaint(paint);
    this.count++;
  }

  arc(
    x: number,
    y: number,
    radius: number,
    startAngle: number,
    sweepAngle: number,
    paint: CanvasBinaryPaint,
  ): void {
    const fill = paint.fill;
    if (fill !== undefined && paint.stroke === undefined) {
      let o = this.offset;
      if (o + 27 > this.bytes.length) this.ensure(27);
      const b = this.bytes;
      const dv = this.view;
      b[o] = 3;
      b[o + 1] = 1;
      dv.setFloat32(o + 2, x, true);
      dv.setFloat32(o + 6, y, true);
      dv.setFloat32(o + 10, radius, true);
      dv.setFloat32(o + 14, startAngle, true);
      dv.setFloat32(o + 18, sweepAngle, true);
      b[o + 22] = 0;
      b[o + 23] = fill[0];
      b[o + 24] = fill[1];
      b[o + 25] = fill[2];
      b[o + 26] = fill[3];
      this.offset = o + 27;
      this.count++;
      return;
    }
    this.ensure(22);
    this.u8(3);
    this.u8(this.paintFlags(paint));
    this.f32(x);
    this.f32(y);
    this.f32(radius);
    this.f32(startAngle);
    this.f32(sweepAngle);
    this.writePaint(paint);
    this.count++;
  }

  finish(): Uint8Array {
    this.view.setUint32(4, this.count, true);
    return this.bytes.subarray(0, this.offset);
  }
}

/** Create a reusable packed `ZCV1` binary canvas command buffer to avoid per-frame JS object allocations. */
export function createCanvasBuffer(initialCapacity = 1024): CanvasCommandBuffer {
  return new BufferImpl(initialCapacity);
}
