import { readFile } from "node:fs/promises";
import { compare, merge, type Report } from "./bench-broker-port/report.js";

try {
  const files = process.argv.slice(2);
  const combine = files[0] === "--merge";
  if (combine) files.shift();
  if (combine ? files.length < 1 : files.length !== 2) {
    throw new Error("Usage: bench-broker-port-compare.ts <before.json> <after.json> | --merge <run.json> ...");
  }
  const reports = await Promise.all(files.map(async file => {
    try {
      return JSON.parse(await readFile(file, "utf8")) as Report;
    } catch (error) {
      throw new Error(file + ": " + String(error));
    }
  }));
  console.log(combine ? JSON.stringify(merge(reports), null, 2) : compare(reports[0]!, reports[1]!));
} catch (error) {
  console.error("bench-broker-port-compare:", String(error));
  process.exitCode = 1;
}
