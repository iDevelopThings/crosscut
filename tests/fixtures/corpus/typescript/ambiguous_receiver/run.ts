class Printer {
  run(): void {}
}

class Runner {
  run(): void {}
}

export function go(printer: Printer): void {
  printer.run();
}
