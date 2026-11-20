import { Base } from "./base";
import * as path from "node:path";

// Größe: not ASCII.
export interface Shape extends Named<string> {
  area(): number;
  readonly label: string;
}

export type Radius = number;

enum Kind { Circle, Square = 2 }

export const LIMIT = 10;
let current: Shape | undefined;

namespace Geometry {
  export function unit(): number { return 1; }
}

export abstract class Figure extends Base implements Shape {
  #secret = 0;
  label = "figure";
  abstract area(): number;
  describe(): string { return path.join(this.label, String(this.area())); }
}

export class Circle extends Figure {
  constructor(private radius: Radius) { super(); }
  area(): number { return Math.PI * square(this.radius); }
}

export const square = (v: number): number => v * v;
function* ids() { yield 1; }
declare function external(name: string): void;
const circle = new Circle(2);
const [first, second] = [1, 2];
export const { width, height: tall } = { width: 1, height: 2 };

export * from "./all";
export { Kind as Sort } from "./kinds";

class Box<T> {
  constructor(public item: T) {}
}

declare module "ext" {
  function hook(): void;
}
