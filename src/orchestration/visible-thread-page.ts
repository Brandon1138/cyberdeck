// SessionRecord uses UTC ISO timestamps. Normalize optional seconds and trailing
// fractional zeros without losing sub-millisecond precision to Date.parse.
function threadCreationKey(createdAt: string): string {
  const utc = createdAt.slice(0, -1);
  if (utc.length === 16) return `${utc}:00`;
  return utc.includes(".") ? utc.replace(/\.?0+$/u, "") : utc;
}

export function visibleThreadPage<T extends { id: string; createdAt: string; cwd: string }>(
  records: readonly T[],
  request: { actorSessionId: string; cursor: number; limit: number },
  scope: { kind: string; cwd?: string },
) {
  const visible = records.filter((record) =>
    record.id !== request.actorSessionId && (scope.kind === "fleet" || (scope.kind === "workspace" && scope.cwd === record.cwd))
  );
  // Match the native agent.thread.list order independently of catalog and Fleet order.
  // Use immutable creation time so new activity cannot move a thread between pages.
  visible.sort((a, b) => {
    const left = threadCreationKey(a.createdAt);
    const right = threadCreationKey(b.createdAt);
    if (left !== right) return left > right ? -1 : 1;
    return a.id < b.id ? -1 : a.id > b.id ? 1 : 0;
  });
  const page = visible.slice(request.cursor, request.cursor + request.limit);
  const nextCursor = request.cursor + page.length;
  return { page, total: visible.length, nextCursor };
}
