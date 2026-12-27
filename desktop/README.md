# Cyberdeck Desktop

Cyberdeck Desktop is a separate Rust and GPUI app for macOS. It connects to the same local Cyberdeck broker as the CLI. Keep the broker running when you close Desktop. It owns the sessions, terminal control and history.

## Build and run

Use Xcode, Rust 1.100.0 via rustup, and the repository's pinned Node 24.18 and pnpm versions. Use the standalone Node binary from mise so the app does not depend on Homebrew libraries. From a checkout with the locked CLI development dependencies installed and the Cargo dependencies cached, run

```sh
mise exec -- desktop/build.sh --release --offline
open "desktop/target/Cyberdeck Desktop.app"
```

The build uses two Cargo jobs and the committed lockfile. Omit `--offline` on a machine that needs to fetch the locked crates. Without `--release` the build uses the development profile at the same path. The app contains the private CLI adapter, standalone Node, licenses and icons. It uses GPUI runtime shaders. The build signs and verifies it locally with an ad hoc identity. Distribution signing and notarization are separate steps.

Desktop does not install a broker, register a service or bundle providers. If the broker is offline, Desktop retries the connection. For an alternate broker, set `CYBERDECK_BROKER_SOCKET` to an absolute path when launching the executable inside `Contents/MacOS`.

## Navigate

| Shortcut | Action |
| --- | --- |
| ⌘1 / ⌘2 | Choose compact or wide Fleet, leaving the workspace open or closed |
| ⌘3 / ⌘B | Toggle the workspace or Fleet |
| ⌘K | Search across all sessions |
| ⌥⌘↑ / ⌥⌘↓ | Select the previous or next visible session |
| ⌘N / ⌘L | Start a new conversation or focus the composer |
| Return / ⇧Return | Send or insert a line break in a message |
| ⌘P | Open the file browser and filter visible paths |
| ⇧⌘G | Switch between the source workspace and local Git changes |
| ⌘R | Reload the selected history or reopen a closed CLI adapter |
| ⌘W / ⌘Q | Close Desktop and leave broker sessions running |

Drag a divider to resize. Double-click it to restore that preset or choose **View → Reset Pane Sizes**. Fleet remembers separate widths for compact and wide layouts with and without the workspace. The right pane has its own width. On small windows, the app keeps the conversation usable by hiding optional columns and switching between the file tree and source.

The Live, Unread and History tabs follow the CLI hierarchy. Expand or collapse projects and parents with their chevrons. Counts include folded workers. The activity shortcuts filter by `is:working` and `is:alert`. Combine them with search terms for names, paths, providers, models, status or session IDs. Use ↑ and ↓ to step through matches, Return to open one or Escape to clear the search. Mark a reply as read explicitly from the conversation header.

## Work in a conversation

The transcript shows prompts, replies, instructions and lifecycle events. Tool output and raw terminal frames stay out of chat. Select text, copy the original message or use **Code** for a single fenced snippet. Recorded links are inert and embedded images use a local placeholder. Use the down arrow by the composer to jump to the latest message and resume following replies.

New conversations start detached. Choose the folder, provider and sandbox first. Desktop defaults to read-only. A provider that requires workspace write access needs an explicit choice. Model and effort default to the provider settings. The CLI and broker validate the request. When available, the attachment picker accepts up to eight PNG, JPEG or WebP paths on the first prompt. Switching providers clears previous provider settings and attached images.

Observed native agents, sessions controlled elsewhere, unconfirmed runtimes and provider prompts are read-only. Use the CLI or provider session for interactive approvals and terminal control. Desktop keeps unsent text and selection positions separately for each conversation in memory. A pending submission holds that draft while you can prepare another. Approval, model and sandbox changes for existing sessions stay with the broker and provider.

## Inspect the project

- **Files** shows the selected local project. Expand directories before filtering their contents with ⌘P. Use ↑, ↓ and Return to open a file or toggle a folder. Escape clears the filter and returns to the composer. The file tree and preview share the pane at widths of at least 520 points. In narrower panes use the folder-tree button to switch views. Tab arrows appear when the open files overflow.
- **Source** previews regular UTF-8 files up to 512 KiB. It skips hidden entries and symbolic links, including links in the project path. The tree shows at most 600 entries, with a 10,000-entry scan limit per directory and a depth limit of 24. Use Refresh after files change.
- **Changes** runs local Git in the background. It lists staged, unstaged, conflicted and untracked paths under the selected folder. Tracked diffs compare the working file with the snapshot commit, combining staged and unstaged edits. Untracked files appear as additions. A symlink can show its target path but Desktop does not open the target. Use ↑ or ↓ in the list, Return or the file icon to preview the current source, and Refresh to read a new snapshot. The pane never edits, stages or commits files.
- Changes limits status output to 1 MiB and 2,000 paths. Patch output is capped at 512 KiB, 20,000 lines and 4,000 characters per line. Large results are marked as partial. Git runs without a shell, optional locks, external diffs, text conversion, configured clean filters, submodule traversal, lazy fetch or remote protocols. A repository with unavailable objects may have no preview.

## Continuity and recovery

The operator socket is opened by a disposable subprocess. The private versioned JSON Lines pipe exposes a fixed set of actions. It has no shell or arbitrary RPC passthrough. Desktop never issues attach, stop or broker lifecycle commands. The adapter in `src/cli/desktop.ts` reuses the CLI's RPC client, Fleet snapshot feed, hierarchy, visit state and permission rules.

Only selected history is paged. Connection, selection and generation checks reject stale operations. A send requires a fresh check of the target and a positive acknowledgement. A reconnect never resends messages. If a submission loses its receipt, inspect the conversation or Fleet first. **I checked delivery** removes the hold without sending anything. A new send always requires a separate action.

On broker loss the last confirmed snapshot stays visible. If the CLI adapter exits, **Reconnect** or ⌘R starts a fresh one and requests the selection. Existing messages remain visible until a replacement page arrives.

The broker-scoped preference files in `~/Library/Application Support/Cyberdeck Desktop/` contain the last selected session UUID and layout settings. They do not contain project paths, drafts, attachments or transcripts. Relaunch revalidates the selection against a Fleet snapshot. An unavailable saved ID falls back to a visible conversation without replacing the saved choice. Quitting discards unsent drafts and file tabs.

## Local verification

The fixture requires the built CLI in `dist` and a debug native broker in `native/target/debug`. With the same toolchains and cached dependencies, run the following from the repository root. Build the ordinary app first using the release command above.

```sh
mise exec -- pnpm build
cargo +1.100.0 build --locked --offline -j 2 --manifest-path native/Cargo.toml -p cyberdeck-broker --no-default-features
cargo +1.100.0 test --locked --offline -j 2 --manifest-path desktop/Cargo.toml
cargo +1.100.0 test --locked --offline -j 2 --manifest-path desktop/Cargo.toml --features visual-test
mise exec -- node desktop/tests/acceptance.mjs
mise exec -- node desktop/tests/bundle.mjs
mise exec -- desktop/build.sh --offline --visual-test
mise exec -- node desktop/tests/window.mjs
mise exec -- node desktop/tests/interactions.mjs
```

The first acceptance cases also run alone with `--engine-only`. They script the RPC boundary without opening a socket. Headless GPUI tests use in-memory commands and preferences. Integration tests run the real CLI and a disposable native broker with a temporary home, private socket, and deterministic terminal provider. No provider credentials are needed. The ordinary bundle smoke test verifies the signature and confirms that opening Fleet leaves terminals detached.

The separate test app in `desktop/target/test/` dispatches input inside its own GPUI window and saves Metal-rendered frames in `desktop/target/proof-phase2/`. The two `sample-*` frames show a synthetic 15-row Fleet in the renderer only. The test checks that exactly two real fixture sessions and the three expected inputs remain. Run a subset with `node desktop/tests/interactions.mjs review recovery`. The available stages are `splits`, `focus`, `review`, `attention` and `recovery`. They cover pane resizing, keyboard navigation, local diffs, a provider prompt, a disposable broker restart and loss of the test app's own adapter. The ordinary bundle excludes the visual driver. These checks do not qualify live providers or distribution signing.
