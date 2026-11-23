// Valid TypeScript that tree-sitter-typescript 0.23.2 cannot parse, each fixed in the
// vendored grammar (third_party/tree-sitter-typescript/PATCHES.md): `typeof import(...)` as
// a call's type argument, and a tuple type argument to a tagged template.
export async function load() {
  const actual = await importOriginal<typeof import("./shapes")>();
  return actual;
}

export const rows = surql<[Row[]]>`select * from row`;

export function after(): number {
  return count();
}
