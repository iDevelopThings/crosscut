interface Shape {
  area(): number;
}

class Circle implements Shape {
  area(): number {
    return 3.14;
  }
}

class Square implements Shape {
  area(): number {
    return 1;
  }
}

export function measure(shape: Shape): number {
  return shape.area();
}
