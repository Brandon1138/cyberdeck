import { uuid } from "./pilot-core.mjs";

// Keep a private operator's cutover local to their installation. This is a
// delivery filter, never a migration, deletion or a substitute for verifying
// the issue's owner, identity, age and exact body at the point of use.
export function createDeliveryWindow(policy = { through: 0, previous: [] }) {
  if (!Number.isSafeInteger(policy?.through) || policy.through < 0 ||
      !Array.isArray(policy.previous) ||
      !policy.previous.every(id => typeof id === "string" && uuid.test(id))) {
    throw new Error("Invalid private delivery window");
  }
  const { through } = policy;
  const previous = new Set(policy.previous.map(id => id.toLowerCase()));
  function eligible(issue) {
    if (!Number.isSafeInteger(issue?.number) || issue.number <= through) return false;
    try {
      const id = JSON.parse(issue.body)?.id;
      if (typeof id === "string" && previous.has(id.toLowerCase())) return false;
    } catch {
      // The normal validator owns the disposition of malformed new issues.
    }
    return true;
  }
  const live = row => eligible(row.issue);
  return {
    activeQueue(api) {
      return { ...api, list: async () => (await api.list()).filter(eligible) };
    },
    liveOnly(ledger) {
      return {
        ...ledger,
        unfinished: () => ledger.unfinished().filter(live),
        pending: () => ledger.pending().filter(live),
      };
    },
    summarizeQueue(ledger) {
      const pending = ledger.pending();
      const held = pending.filter(row => !live(row));
      return {
        heldThrough: through,
        heldRequests: ledger.unfinished().filter(row => !live(row)).map(row => row.issue.number),
        heldOutbox: held.map(({ issue, packet }) => ({
          issueNumber: issue.number, sequence: packet.seq, status: packet.status,
        })),
        outbox: pending.length - held.length,
      };
    },
  };
}
