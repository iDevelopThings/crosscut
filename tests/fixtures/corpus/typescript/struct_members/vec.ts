export class Vec {
  x = 0;

  length(): number {
    return this.x;
  }
}

export function byValue(v: Vec): number {
  return v.length() + v.x;
}

export function assign(v: Vec): void {
  v.x = 2;
}
