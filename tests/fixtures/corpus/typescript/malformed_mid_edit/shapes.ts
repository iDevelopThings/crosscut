export class Circle {
  radius: number;

  constructor(r: number) {
    this.radius = r;
  }

  area(): number {
    return 3.14 * square(this.radius);
  }
}

function square(x: number): number {
  return x * x;
}

export function total(): number {
  return new Circle(1).area();
}
