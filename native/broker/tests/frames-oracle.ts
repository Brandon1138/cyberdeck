// Run with Node 24 and --import tsx. The client corpus supplies the input lines.
import { readFileSync, writeFileSync } from "node:fs";
import { ClientFrameSchema } from "../../../src/broker/protocol/frames.js";
import { JsonlDecoder, encodeFrame } from "../../../src/broker/protocol/jsonl.js";

const fixtures = new URL("./fixtures/", import.meta.url);
const clients = new URL("client-frames.json", fixtures);
const lines: {line: string}[] = JSON.parse(readFileSync(clients, "utf8"));
const answers = lines.map(({ line }) => {
  const [frame] = new JsonlDecoder(ClientFrameSchema).push(Buffer.from(line + "\n"));
  return { line, expected: encodeFrame(frame).toString() };
});
writeFileSync(clients, JSON.stringify(answers, null, 2) + "\n");

const numbers = [1000000000000000.2, 123456789012345.12, -0, 1e-7, 1e-6, 1e20, 1e21, Number.MAX_VALUE, Number.MIN_VALUE];
const replies = numbers.map(n => encodeFrame({type: "response", id: 1, ok: true, result: {n}}).toString());
writeFileSync(new URL("server-numbers.json", fixtures), JSON.stringify(replies, null, 2) + "\n");

// Keep raw input separate from the TS re-encoding, which normalizes 1e400 to null.
const params = ['"\\ud800"', '"\\udfff"', '['.repeat(128) + '0' + ']'.repeat(128), '1e400', '{"a":[1e400,"\\ud800"]}'];
const dispatch = params.map((value, i) => {
  const line = `{"type":"request","id":${i + 1},"method":"broker.status","params":${value}}`;
  const [frame] = new JsonlDecoder(ClientFrameSchema).push(Buffer.from(line + "\n"));
  if (frame?.type !== "request") throw new Error("TS rejected status");
  return {line, id: frame.id, params: value};
});
writeFileSync(new URL("raw-status.json", fixtures), JSON.stringify(dispatch, null, 2) + "\n");
