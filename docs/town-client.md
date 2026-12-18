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
