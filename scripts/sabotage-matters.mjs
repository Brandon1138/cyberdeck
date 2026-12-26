// Breaks each rule of the matter subsystem on purpose and requires a test to notice.
// Works on a copy: every broken variant is compiled in once behind a switch, then each runs
// with only its own switch on. The working tree is never written. No model, no network.
import { spawn } from "node:child_process";
import { cpSync, mkdtempSync, readFileSync, realpathSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { availableParallelism, tmpdir } from "node:os";
import { basename, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const CORE = "matter/src/matter.rs", SIGNAL = "matter/src/signal.rs", STORE = "broker/src/store/matters.rs";
const SERVICE = "broker/src/methods/matters/mod.rs", PUMP = "broker/src/methods/matters/pump.rs";
// [what goes wrong, file, text before (kept, makes it unique), expression, broken expression]
const RULES = [
  ["a position on superseded text counts", CORE, "Some(p) if ", "p.revision != *revision", "false"],
  ["a new proposal inherits old acceptances", CORE, "positions: ", "BTreeMap::from([(by, Stance::Accept)])",
    "{ let mut all = self.proposal.as_ref().map(|p| p.positions.clone()).unwrap_or_default(); all.insert(by, Stance::Accept); all }"],
  ["one acceptance is agreement", CORE, "!objected && ", "accepts >= 2", "accepts >= 1"],
  ["an objection can be outvoted", CORE, "complete && ", "!objected", "true"],
  ["silence is consent", CORE, "let complete = ", "p.positions.len() == self.charter.seats().count()", "true"],
  ["dissent is left out of the record", CORE, "if ", "spread\n            .iter()\n            .any(|v| matches!(v, View::Objected { .. } | View::Abstained { .. }))", "false"],
  ["anyone can withdraw a matter", CORE, "Act::Withdraw { .. } if ", "by != Seat::OPENER", "false"],
  ["anyone can settle a split", CORE, ") -> Result<Decision, Refusal> {\n        if ", "by != Seat::OPENER", "false"],
  ["an uninvited answer counts", CORE, "if ", "owed == Some(&Reply::Owed)", "true"],
  ["a lost seat can still act", CORE, "if ", "self.is_vacant(by)", "false"],
  ["a late act counts", CORE, "if ", "now >= self.charter.deadline()", "false"],
  ["the deadline never closes anything", CORE, "!self.is_open() || ", "now < self.charter.deadline()", "true"],
  ["the act limit is ignored", CORE, "", "(self.acts >= self.charter.max_acts())", "false"],
  ["one reply closes a question to several", CORE, "if ", "replies().all(|r| *r != Reply::Owed)", "replies().any(|r| *r != Reply::Owed)"],
  ["a lost participant is recorded as an answer", CORE, "return Some(if ", "replies().any(|r| *r == Reply::Vacant)", "false"],
  ["a log can assert its own outcome", CORE, "if ", "*outcome != expected", "false"],
  ["a cut-off log is accepted", CORE, "if ", "matter.is_open() && matter.reached().is_some()", "false"],
  ["a matter can wait on nobody", SIGNAL, "if ", "owed.is_empty()", "false"],
  ["the reminder never comes", SIGNAL, "let reminder = ", "(now.0 >= half)", "false"],
  ["a retry after a crash is a new message", PUMP, "matter_send(&to, ", "&d.message", "String::leak(uuid(&format!(\"{:?}\", std::time::Instant::now())))"],
  ["a message is sent before it is recorded", PUMP, "",
    "self.store.lock().plan(id, &delivery).map_err(store_error)?;\n            self.hand_over(id, &delivery, address)?;",
    "self.hand_over(id, &delivery, address)?; self.store.lock().plan(id, &delivery).map_err(store_error)?;"],
  ["a replacement is not told what it owes", PUMP, "=> {\n                    ", "same || !matches!(signal, Signal::Owed(_) | Signal::Reminder(_))", "true"],
  ["a question nobody needs answered stays queued", PUMP, "if ", "!current || stranded", "stranded"],
  ["a crash revives a question nobody needs answered", PUMP, "None if ", "!current", "false"],
  ["a brief absence costs the seat", PUMP, "if ", "now.0.saturating_sub(since.0) >= GRACE_MS", "true"],
  ["a dead session is never noticed", PUMP, "if ", "now.0.saturating_sub(since.0) >= GRACE_MS", "false"],
  ["one damaged matter stops the rest", PUMP, "if ", "e.code == \"TEST_CRASH\"", "true"],
  ["a grant's scope is ignored", SERVICE, "if ", "!Agents::feed_allows(opener, \"workflow.run\", session.as_deref(), &cwd)", "false"],
  ["an outsider gets a seat", SERVICE, "", "matter.charter().seat_of(me.as_str())", "Some(Seat::OPENER)"],
  ["a reused request ID passes for a retry", SERVICE, "if ", "prior != request", "false"],
  ["one agent can open matters without limit", SERVICE, "if ", "store.opened_by(me.as_str()).map_err(store_error)? >= MAX_OPEN", "false"],
  ["a switched-off Strigoi accepts messages", SERVICE, "Ok(if ", "state[\"desired\"] != \"enabled\"", "false"],
  ["a late decision reaches nobody", STORE, "", "tx.execute(\"UPDATE matters SET live = 1 WHERE id = ?1\", [id])?;", ""],
  ["other users can read the file", STORE, "Permissions::from_mode(", "0o600", "0o644"],
];

const native = fileURLToPath(new URL("../native", import.meta.url));
const root = realpathSync(mkdtempSync(join(tmpdir(), "cd-sabotage-")));
const env = { ...process.env, CARGO_TARGET_DIR: resolve(process.env.CARGO_TARGET_DIR ?? join(native, "target")),
  CARGO_PROFILE_TEST_DEBUG: "0", CARGO_INCREMENTAL: "0" };
delete env.CYBERDECK_SABOTAGE;
const children = new Set();
/** Resolves with the output. Stops as soon as `enough` is seen. */
function run(command, args, options, enough) {
  return new Promise(done => {
    const child = spawn(command, args, { stdio: ["ignore", "pipe", "pipe"], ...options });
    children.add(child);
    let out = "", hung = false;
    const timer = setTimeout(() => { hung = true; child.kill("SIGKILL"); }, 600_000);
    for (const stream of [child.stdout, child.stderr]) stream.on("data", chunk => {
      out += chunk;
      if (enough?.test(out)) child.kill("SIGKILL");
    });
    child.on("close", code => { clearTimeout(timer); children.delete(child); done({ code, out, hung }); });
  });
}
async function main() {
  cpSync(native, join(root, "native"), { recursive: true, filter: path => basename(path) !== "target" });
  // The crates embed a few files from outside native/. Those are only read.
  for (const name of ["contrib", "docs", "package.json", "src", "tests"]) symlinkSync(join(native, "..", name), join(root, name));
  const at = file => join(root, "native", file);
  RULES.forEach(([rule, file, before, good, bad], n) => {
    const source = readFileSync(at(file), "utf8");
    // An earlier rule may already have wrapped the same expression, always keeping the original.
    const parts = source.split(before + good);
    const wrapped = source.split(`{ ${good} }`);
    const [pieces, lead] = parts.length === 2 ? [parts, before] : [wrapped, null];
    if (pieces.length !== 2) throw new Error(`"${rule}" no longer matches ${file} exactly once. Update this script with the code.`);
    const choice = `(if cyberdeck_matter::sabotaged(${n}) { ${bad} } else { ${good} })`;
    const replaced = good.endsWith(";") ? choice.slice(1, -1) : choice;
    writeFileSync(at(file), pieces.join(lead === null ? `{ ${replaced} }` : lead + replaced)
      .replaceAll("cyberdeck_matter::sabotaged", file.startsWith("matter/") ? "crate::sabotaged" : "cyberdeck_matter::sabotaged"));
  });
  writeFileSync(at("matter/src/lib.rs"), readFileSync(at("matter/src/lib.rs"), "utf8") + `
#[doc(hidden)]
pub fn sabotaged(rule: u32) -> bool {
    static RULE: std::sync::OnceLock<Option<u32>> = std::sync::OnceLock::new();
    *RULE.get_or_init(|| std::env::var("CYBERDECK_SABOTAGE").ok()?.parse().ok()) == Some(rule)
}
`);
  const began = Date.now(), seconds = since => `${((Date.now() - since) / 1000).toFixed(1)}s`;
  const build = await run("cargo", ["test", "--locked", "--no-run", "--message-format=json-render-diagnostics",
    "-p", "cyberdeck-matter", "--test", "rules", "-p", "cyberdeck-broker", "--lib"], { cwd: at(""), env });
  const binaries = build.out.split("\n").filter(line => line.startsWith("{")).map(line => JSON.parse(line)).filter(m => m.executable);
  const find = name => binaries.find(m => m.target.name === name)?.executable;
  const suites = { matter: [find("rules"), []], broker: [find("cyberdeck_broker"), ["methods::matters"]] };
  if (build.code !== 0 || !suites.matter[0] || !suites.broker[0]) throw new Error("The altered copy does not build:\n" + build.out.split(/\n(?=error|warning)/).filter(l => l.startsWith("error")).join("\n"));
  const test = (suite, rule) => run(...suites[suite], { cwd: at(suite), env: rule === undefined ? env : { ...env, CYBERDECK_SABOTAGE: String(rule) } },
    rule === undefined ? undefined : /^test .* FAILED$/m);
  // Unbroken, the same binaries must pass, or a failure below would prove nothing.
  for (const { code, out } of await Promise.all(Object.keys(suites).map(suite => test(suite)))) {
    if (code !== 0 || !/ [1-9]\d* passed; 0 failed/.test(out)) throw new Error("The unbroken copy fails:\n" + out);
  }
  console.log(`built and passing unbroken in ${seconds(began)}`);
  let missed = 0;
  const queue = RULES.map((rule, n) => [n, rule]);
  await Promise.all(Array.from({ length: Math.max(2, Math.floor(availableParallelism() / 3)) }, async () => {
    for (let next = queue.shift(); next; next = queue.shift()) {
      const [n, [rule, file]] = next;
      const start = Date.now();
      const { out, hung } = await test(file.split("/")[0], n);
      const by = out.match(/^test (\S+) .*FAILED$/m)?.[1].replace("methods::matters::tests::", "");
      if (!by) missed++;
      console.log(by ? `caught  ${rule}  (${by}, ${seconds(start)})` : `MISSED  ${rule}${hung ? "  (hung)" : ""}`);
    }
  }));
  console.log(`${RULES.length - missed} of ${RULES.length} broken rules caught`);
  process.exitCode = missed ? 1 : 0;
}
process.on("exit", () => {
  for (const child of children) child.kill("SIGKILL");
  rmSync(root, { recursive: true, force: true });
});
for (const signal of ["SIGINT", "SIGTERM"]) process.on(signal, () => process.exit(1));
await main().catch(error => { console.error(error.message); process.exitCode = 1; });
