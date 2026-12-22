# Private queue receipts

The relay verifies the owner and issue identity before recording a fresh Strigoi message locally. It flushes a receipt to the private issue before it checks resident availability or collects worker results. The owner can see that the message reached the Mac even if a provider is busy.

| What the owner sees | Evidence |
| --- | --- |
| Received | The relay saved the message. Strigoi may still be busy or unavailable. |
| Held | A recovery or availability check blocked delivery, or the broker only admitted the message to its inbox. |
| Forwarded | The broker accepted a handoff. A rendered prompt alone provides no proof of a read. |
| Unknown | Delivery could have taken effect. The relay preserves the record and avoids sending again. |
| Reply | The recipient sent an explicit reply for this request. A provider finishing a turn cannot supply that reply. |

Use `node pilot.mjs pending "$STATE"` to inspect the last proven step, the broker identifiers when known, and any pending reply. A closed issue stops publication. The local ledger retains the outcome.

## Preserving an existing backlog

Before upgrading an existing deployment, back up its SQLite ledger with the SQLite backup API. Record the last issue number you intend to hold and any prior request IDs that must stay held across copied issues. The optional `deliveryWindow` object belongs in the owner's private configuration. This example uses synthetic values.

```json
{
  "deliveryWindow": {
    "through": 25,
    "previous": ["11111111-2222-4333-8444-555555555555"]
  }
}
```

In this example, the relay skips issues through 25 and any later issue carrying the listed ID. The same filter applies to recovery and pending publications. Inspect `heldThrough`, `heldRequests`, `heldOutbox` and the active `outbox` count before starting delivery. Keep the window in place across upgrades. Omitting it enables normal processing of all eligible issues, which is appropriate for a fresh installation. An invalid window stops startup.

The delivery filter never deletes a row or changes an issue. A held item needs a separate operator decision before any deliberate follow-up. For a request with uncertain delivery, verify the existing broker record first.

## Local checks

From the repository root, run `node --test contrib/workspace-operator/*.test.mjs` with Node 24. The suite uses temporary local sockets and simulated providers. No private queue, secrets or production ledger are required.
