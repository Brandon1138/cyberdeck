# Managed Claude Auto

Interactive Claude workers and orchestrators use native `--permission-mode auto` on start and resume. Auto reviews actions and can still request operator input. Cyberdeck denies the native EnterPlanMode tool, retains existing tool denials and supplies no automatic tool allowlist. It does not answer dialogs or cycle permission modes to make a launch succeed.

## Compatibility

* A new Claude worker with an omitted sandbox uses `workspace-write`. Fleet displays the boundary for the new launch independently of the highlighted thread. Orchestrators already request workspace-write.
* Existing `approvalMode: prompt` requests and saved `permissioned` preferences resolve to Auto. Historical records remain readable. A successful resume records Auto on the new generation.
* An explicit or stored host `read-only` request fails with `PROVIDER_SANDBOX_UNSUPPORTED` before spawn. This includes bounded headless command construction. The host has no independent Claude workspace write barrier. Use a provider with a native read-only sandbox or explicitly choose a read-only OrbStack worker where it is available.
* Only the guest adapter can rely on the OrbStack workspace mount. The executor creates a read-only bind mount and inspects its source, destination and RW flag before starting or resuming a guest. The worker's private provider home and temporary storage are still writable. This guarantee covers the workspace. It does not restrict external services. Executor selection is unchanged and no host fallback is allowed.

## Runtime integration

The optional adapter check `validateSandbox` in TypeScript and `validate_sandbox` in Rust rejects unsupported host requests before provisioning or detaching an old generation. The guest wrapper checks the executor choice and delegates final validation to the guest builder and mount inspection. The builder also enforces this rule for direct callers.

The optional adapter verification step (`verifyLaunch` in TypeScript and `verify_launch` in Rust) runs against the newly spawned terminal on **both** start and resume, before publishing a handle. It is observation-only. The container wrapper forwards it to the provider. Claude defers the first prompt until verification. A fresh, rendered idle composer must show Claude's Auto footer. A different mode, an unreadable screen, or missing evidence must fail closed with `PROVIDER_PERMISSION_MODE_NOT_APPLIED`. The broker requests termination and runs launch cleanup on failure. A prior generation's launch record or replay cannot satisfy the check.

A provider that cannot display the expected footer, including one parked at onboarding or trust, cannot be admitted. Handle prerequisite dialogs separately. Later operator changes are outside the admission check. Bounded headless jobs share the Auto flag and host refusal but have no interactive screen. There is no new wire field or grant. Verification here uses synthetic terminals and synthetic container inspection data. Real CLI versions, accounts, models and OrbStack need separate authorized acceptance.
