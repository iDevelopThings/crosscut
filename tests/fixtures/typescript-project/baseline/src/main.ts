import { add } from "./math";
import data from "./data.json";
import { greet } from "greet";

export const total: number = add(data.count, 1);
export const message: string = greet("fixture");
