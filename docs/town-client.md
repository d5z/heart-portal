# Town-Client integration

The `main` branch supports both standalone Portal and Town-Client.
Town-Client pins this repository as a source submodule, builds it on each target
platform, and ships it inside the client release. No separate Portal release is
needed for client updates.

Both distributions use the same binary and build command; no desktop-only build
feature is required. Standalone releases default to `full-access`, including
existing configs that omit `security.permission_mode`. The bundled example config
also explicitly selects `full-access`. File access can leave the workspace and
commands run on the host without a desktop approval service. Tool enable flags,
an explicitly configured exec allowlist, and OS permissions still apply.

Town-Client passes `--permission-mode` on every launch, overriding the config's
mode with the user's saved `supervised` (Ask every time, the client default) or
`full-access` (Full access) policy. The client migrates old `auto-review` and
read-only settings to `supervised`; the engine accepts `auto-review` only as a
compatibility alias for `supervised`. Commands and file modifications each need
consent in this mode, with no automatic reviewer or remembered per-operation grants. Client registration via `HEART_PORTAL_CLIENT_FILE` provides
scene commands and tool approvals. Absence of a client handler does not bypass
an explicitly selected restricted mode.

The bundled runtime advertises `executorPermissions` through the local Work
capability file. For desktop Pi tool calls, `permissions.internal` in
`work-agent-connections.json` may restrict Full access to Ask every time.
An absent override follows the desktop setting. A stored full-access value
cannot grant access beyond the desktop policy. Existing requests stay pending.

Each approval travels on its own cancellable local request. Desktop may park a
dialog while the original invocation stays pending. A permission change cannot
release an existing request. Only an explicit `allow-once` permits execution,
and Portal checks the resolved file target again before applying consent.
Closing the caller's transport or stopping the task cancels the request.
Task budgets and deadlines set by external callers still apply.

The local `subagent-setup` CLI is an explicit administrator operation and can
save the model configuration without a running desktop approval service. It
preserves the saved permission mode; remote `portal_subagent_setup` tool calls
still require approval in restricted modes. Cancelling setup or stopping Portal
cancels the installer and its child processes.

Being can call `portal_client` with `{"operation":"/help"}` to discover Desktop
services and the built-in tools advertised by this Portal. This read-only lookup
reads the authenticated Desktop registry on every call. The empty object returns
capability names, descriptions and usage. No user data is read during discovery.
Pass `{"capability":"scene"}` for the conversation catalog or add
`"operation":"scene.create.help"` to look up one operation.

The service catalog and the spawn tool describe the same subagent limits.
Independent tasks start with a separate conversation. The local task environment
determines tool access. Being should provide only the necessary authorized
context and keep credentials out of the task brief.

Desktop advertises `capabilityProtocol: 2` in its protected loopback registration.
Portal sends public operations through the capability runtime. Discovery reads no
business records. Under supervision the desktop prompts for data access and
changes, using the existing business confirmation for operations such as task
deletion. The shell switch still controls execution. Upgrade Portal and Desktop together. A protocol mismatch fails the call.
Never replay an uncertain mutation. Check the resource owner’s receipt first.

The catalog exposes Work as `tools.work = "portal_work"`. Use `portal_work`
for Work discovery, requests and result lookups. Calling `portal_client` with
`capability: "work"` fails before dispatch. The desktop normalizes the Work CLI
and structured requests against the same action schema before approval.

Computer use is exposed as `portal_computer` only when the connected Desktop
advertises `computerProtocol: 1` alongside capability protocol 2. Call `{}` for
the catalog and `{"operation":"computer.observe.help"}` for the operation
schema and example. Supply arguments through `input` or `input_json`.
Prefer the dedicated tool. If the main chat exposes only `portal_client`, use
`{"capability":"computer","operation":"computer.observe.help"}`. When the capability
is absent, only the exact `computer` group and `computer.*` operations select
this route. Both spellings use the same registration checks, scene binding,
permissions and MCP image handling. Discovery
works in read-only mode. Operations require the originating scene and remain
subject to Portal and Desktop permission policies. Pi subagents with a source
scene use the same dedicated tool. The task-scoped broker supplies its task ID
and scene as private transport metadata. Desktop requests confirmation for data access and actions when Portal, the
executor or the client requires supervision. Full access skips these prompts
when all three allow it. Existing requests still require a decision. Cancelling the tool call closes its connection and
cancels the pending Desktop request. Other Desktop commands remain unavailable
to subagents. Submit authorized operations through the tool. The Desktop prompt
collects any approval required by the current policy.

Use `computer.batch` for related operations. On macOS, consecutive different
queries for the same window can filter one native scan. Each step keeps its
own cursor and the last page determines the available controls. Reused reads
report `steps[i].reusedSnapshot`. The desktop never carries this optimization
across actions, callers or requests. A guarded draft write with `if_empty:true`
reports `action.draftStatus` and the corresponding step status. A verified
full match or a preserved draft needs no extra observation. An unconfirmed
write requires read-only inspection before any further decision.

On macOS, Cargo links the Swift driver into the Portal executable. The
`--desktop-protocols` handshake advertises `nativeComputerProtocol: 1`.
Being requests Accessibility and Screen Recording when needed and starts
the bundled Portal directly in `--desktop-computer` mode. A dedicated pipe on
file descriptor 3 carries preview controls and local frames separately
from tool traffic. Portal checks the parent before accessing windows. The background service never owns this
input session. Building this target requires Xcode Command Line Tools.

On macOS, omit `activate` and `foreground` for ordinary operations. Portal
works in the background. If a menu, dialog or native event requires focus
before delivery, Portal automatically brings the target window forward under
the same permissions. Never force a switch or ask the user to switch for you.
The user can select View app in the live preview at any time.

A launch receipt confirms a process. On macOS, `hasOnScreenWindow` reports
whether a standard window was onscreen at the time. On `window_not_found`,
inspect `computer.windows` for that PID before choosing a window ID. An
offscreen window alone cannot establish which Space it is in.
`unreadableOffscreenCount` counts surfaces without an accessible window.
Only if a running macOS app has no readable window and no specific window
or snapshot was requested, use `computer.observe` or `computer.screenshot`
with `{app, foreground:true}` to request one reopen under Portal execution
permissions. Preserve any required window ID, index or snapshot.
Verify the same PID after reopening. Background observation and wait never reopen.

On macOS, observations and actions normally include a window screenshot. Set
`screenshot:false` when the controls suffice. Use `computer.observe` with
`{app,window_id,screenshot:true}` for an explicit capture or `computer.screenshot`
with `{app,window_id}` to request a window image with its snapshot. On Windows and Linux, request
screenshots explicitly if the current catalog offers them. Screenshot capture
uses the same Portal permissions as other operations and appears in the approval
card when supervision requires one. Use `query` to find deep controls and
`offset` to continue a truncated observation. On all three platforms, use
`computer.observe` with `{snapshot_id,element}` to read an observed control's
subtree, or use `computer.focus` to focus an observed control. Windows requires
`foreground:true` for focus. Only request it with permission. References are
scoped to the caller and window. Opening a different app does not consume them.
After `stale_snapshot` or `focus_changed`, observe again and verify the target and
current state before proceeding. Never repeat an input whose outcome is uncertain.
Desktop screenshots in JPEG or PNG become separate MCP image blocks for
image-capable models. The default limit is 135,000 bytes before Base64.
Explicit `screenshot_max_edge` or `screenshot_scale` raises the limit to 900,000
bytes (1,200,000 Base64 characters). The latest detailed capture takes priority
over older images in Pi's model request. Live preview uses a separate pipe.
Text-only models receive the observation text and a notice that they cannot see
the image. A disconnected or older Desktop does not advertise this tool.

For a subagent outside the workspace, Portal sends the resolved path to the
private `workdir-check` host command. Desktop checks the active Being's managed
directories and registered projects. This check is unavailable as a model tool.
Disconnects cancel pending calls, including approval waits. The runtime drops
late results and does not reverse completed commits.
Use `context.read` for cached messages and `plugins.available` for enabled plugins. The task bridge rejects desktop commands inside
`portal_exec` even in full-access mode. Shell, file and task-scoped Home web
tools retain their existing permissions. This check controls access through
the bridge and provides no additional OS isolation.

For the built-in Pi executor, Desktop saves verified models in
`[[subagent.profiles]]` and selects the default with `subagent.default_profile`.
The Work capability advertises `modelSelection: true`. Query `run.models` with
`executor: "internal"` to obtain the group and model IDs. A task can pin a
model with `modelSelection: {"provider":"<group ID>","model":"<model ID>"}`.
The group ID refers to a saved configuration. Requests cannot supply a URL
or credentials in this field.

Portal reads the selected configuration at admission and passes it to that
task's Pi worker. A new task without a selection uses the current default.
Follow-ups and retries inherit an explicit choice when omitted. Send
`modelSelection: null` to return to the default. Steering an active task
keeps its current model. Changing a default leaves running tasks alone.
Receipts and task records carry only explicit IDs. If a saved selection is
no longer available, select another model before submitting again.

For custom Google Generative AI endpoints, Desktop and the built-in Pi worker
use the API version in the base URL (`/v1`, `/v1alpha` or `/v1beta`) and default
to `/v1beta` when it is absent. Pi masks the selected key in provider errors
before saving the conversation or reporting a failure to Portal.

Runtime CLI overrides survive installation delegation and supervisor restarts
on macOS and Windows. `@context`, `@scenes`, `@work` and `@plugins` are desktop
commands (`@security-approve` is reserved internally). Other prefixes, such as
cmd's `@echo` and PowerShell's `@(...)`, remain ordinary shell input and follow
the selected shell permission policy.

The client supplies `HEART_PORTAL_CLIENT_MANAGED=1`, `HEART_PORTAL_SUPERVISED=1`
and an explicit `--config`. This launch stays in the client-owned installation
instead of moving to the standalone installation. These environment markers are
lifecycle coordination, not an authorization boundary.

The client stops and disables its OS supervisor, verifies the old engine exited,
then replaces the application and starts the bundled engine with the same config.
Portal's standalone upgrade command rejects client-managed launches. Standalone
Portal installation and upgrades otherwise retain upstream behavior.

`HEART_PORTAL_READY_NONCE` and `HEART_PORTAL_READY_FILE` identify the supervised
launch. Both macOS and Windows publish PID/nonce-bound connection telemetry;
readiness remains independent of cloud reachability. The client owns rollback.

## Verifying a paired change

Run these commands in the Town-Client checkout with this repository at
`heart-portal/`. Build first so the tests exercise the edited engine and the
bundled Pi runtime. The macOS runtime tests use a local model fixture.

```sh
npm run build:portal
PORTAL_TEST_RUNTIME="$PWD/resources/portal-runtime" cargo test --locked --manifest-path heart-portal/Cargo.toml parallel_profiles_and_model_changes_use_private_pi_workers -- --ignored
node tests/portal/pi-tool-bridge.mjs
npm run test:subagent-runtime
npm run test:subagent-runtime -- --work-default-directory
```

The queue test fills the available slots, reloads the Work service, checks that
the waiting task remains queued, then verifies a single launch and acceptance.
When changing the worker's context handling, run
`npm run test:subagent-runtime -- --compaction-only`
to exercise compaction, cancellation and recovery in isolation.

Publish the Portal commit before updating Town-Client's submodule reference.
Check the pair from a fresh recursive checkout. A local build includes unstaged
Portal changes that a contributor cloning the client cannot see.
