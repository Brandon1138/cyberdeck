# Cyberdeck Desktop

A separate macOS app built in Rust and GPUI. Desktop connects to the same local Cyberdeck broker as the CLI. Sessions, provider processes, terminal control, and conversation history remain with the broker. Keep it running when you close the app.

## Run

Build on macOS with Xcode, rustup, Rust 1.100.0, and the repository's Node 24.18 and pnpm versions. Use the official standalone Node binary from mise so the app does not depend on Homebrew libraries. From the repository root run

```sh
rustup toolchain install 1.100.0 --profile minimal
mise exec -- pnpm install --frozen-lockfile
mise exec -- desktop/build.sh --release
open "desktop/target/Cyberdeck Desktop.app"
```

The build produces a locally ad-hoc signed app. It can be moved out of the checkout. The app includes the private CLI adapter, Node runtime, and icons. It uses GPUI runtime shaders. It does not install a broker, register a service, or bundle providers. If the broker is offline, start it with your usual Cyberdeck CLI and Desktop will retry. To connect to an alternate broker, launch the executable inside `Contents/MacOS` with an absolute `CYBERDECK_BROKER_SOCKET`.

## Work in a conversation

| Shortcut | Action |
| --- | --- |
| ⌘1 / ⌘2 | Choose compact or wide Fleet while keeping the workspace open or closed |
| ⌘3 | Show or hide the workspace alongside either layout |
| ⌘B / ⌘K | Toggle Fleet or search by name, provider, or working directory |
| ⌥⌘↑ / ⌥⌘↓ | Select the previous or next visible session |
| ⌘N / ⌘L | Start a new conversation or focus the composer |
| Return / ⇧Return | Send or insert a line break |
| ⌘W / ⌘Q | Close Desktop and leave broker sessions running |

Drag the Fleet or workspace divider to resize. Double-click a divider to clear its override. The workspace shows the current project, open file tabs, and a filter for visible entries. Use Refresh after files change. The viewer is read-only and previews regular UTF-8 files up to 512 KiB. It skips hidden entries and symlinks, with 600 visible entries at most.

Pick an existing conversation to read the recorded prompts, replies, instructions and lifecycle events. Tool output and raw terminal frames stay out of chat. The Fleet tabs use the CLI hierarchy. Mark a reply as read explicitly from the conversation header. Observed native agents, sessions controlled by another client, and unconfirmed runtimes are read-only. Use the CLI for interactive provider approvals and terminal control.

New conversations start detached. Choose the folder, provider, and sandbox before sending. Desktop defaults to read-only. Providers that require workspace write access need an explicit selection. Provider-specific options are checked by Cyberdeck. The attachment picker is available for initial prompts when the provider supports launch attachments.

## Ownership and recovery

- `src/cli/desktop.ts` reuses the CLI's RPC client, Fleet snapshot feed, hierarchy, activity, visit state, and provider permission rules. The build bundles it with esbuild from the locked CLI development dependencies.
- The GUI owns one disposable subprocess with a versioned JSON Lines pipe. The adapter opens the operator socket. It exposes a fixed set of actions, with no arbitrary RPC or shell passthrough. It never issues attach, stop, or broker lifecycle commands.
- Only the selected thread is paged, using the broker cursor. A selection counter prevents a late response from filling a different visit to the same conversation. Desktop sends with the observed generation. The broker performs the final readiness and control checks. Reconnects do not resend messages. Check an uncertain delivery before explicitly retrying.
- The last selected session ID is scoped to the broker in `~/Library/Application Support/Cyberdeck Desktop/`. Drafts and layout adjustments are in memory. Relaunch reads the transcript from the broker.

## Verify locally

After the dependency install and release build, run these from the repository root.

```sh
mise exec -- pnpm build
cargo build --locked --manifest-path native/Cargo.toml -p cyberdeck-broker --no-default-features
cargo +1.100.0 test --locked --manifest-path desktop/Cargo.toml
mise exec -- node desktop/tests/acceptance.mjs
mise exec -- node desktop/tests/bundle.mjs
mise exec -- desktop/build.sh --visual-test
mise exec -- node desktop/tests/window.mjs
```

The tests run a real native broker and CLI with a private socket, temporary home, and deterministic terminal provider. No provider credentials are needed. The visual test builds a separate test bundle, dispatches input inside its own GPUI window, and saves Metal-rendered frames in `desktop/target/proof/`. The ordinary bundle does not include that driver. These checks cover CLI and Desktop coexistence, delegation, refusal of stale and controlled sends, and reopening a non-default session after quitting during a turn. They do not qualify live provider behavior or distribution signing.
