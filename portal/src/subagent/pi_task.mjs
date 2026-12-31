import { readFile, readdir, realpath } from 'node:fs/promises';
import { realpathSync } from 'node:fs';
import { join, extname, sep } from 'node:path';
import { createInterface } from 'node:readline';
import { pathToFileURL } from 'node:url';
import { once } from 'node:events';
import { isDeepStrictEqual } from 'node:util';

const input = createInterface({ input: process.stdin, crlfDelay: Infinity });
// The stdin pipe is owned by Portal. Its EOF also arrives on an abrupt Portal exit.
process.stdin.once('end', () => process.exit(1));
const write = event => process.stdout.write(JSON.stringify(event) + '\n');
let modelKey;
const redactError = message => modelKey && message ? message.replaceAll(modelKey, '[redacted]') : message;
// Import the SDK while the standby process waits for its task.
const cli = pathToFileURL(process.argv[1]);
const piPromise = import(new URL('./index.js', cli));
const imageTypes = { '.jpg': 'image/jpeg', '.png': 'image/png', '.gif': 'image/gif', '.webp': 'image/webp' };
const imageInputUnsupported = '当前 Subagent 模型不支持图片输入。请切换支持图片的模型，或提供文字与字幕。';
const webLookups = new Set(['web_search', 'web_read', 'web_read_page']);
const loadImages = paths => Promise.all((paths ?? []).map(async path => ({
  type: 'image', data: (await readFile(path)).toString('base64'), mimeType: imageTypes[extname(path)],
})));

try {
  const [line] = await once(input, 'line');
  const {
    cwd: targetCwd, toolPort, toolToken, taskKey, portalApiKey, profile, retry, recovery,
    prompt, systemPrompt, provider: configuredProvider, modelId, thinkingLevel, extension, sessionFile, imagePaths,
  } = JSON.parse(line);
  modelKey = taskKey || portalApiKey;
  // Desktop accepts both names. Pi indexes this provider and its credentials by "google".
  const provider = configuredProvider === 'gemini' ? 'google' : configuredProvider;
  if (targetCwd) process.chdir(targetCwd);
  if (toolPort) process.env.PORTAL_TOOL_PORT = String(toolPort);
  if (toolToken) process.env.PORTAL_TOOL_TOKEN = toolToken;
  if (portalApiKey) process.env.PORTAL_SUBAGENT_API_KEY = portalApiKey;

  const {
    AuthStorage, ModelRegistry, SettingsManager, DefaultResourceLoader, SessionManager,
    createAgentSession, loadSkills, formatSkillsForPrompt,
  } = await piPromise;
  const cwd = await realpath(process.cwd());
  const agentDir = process.env.PI_CODING_AGENT_DIR;
  // Each worker executes one task. Explicit profiles must not read another
  // profile's auth.json, models.json overrides, or inherited provider keys.
  const authStorage = profile ? AuthStorage.inMemory() : AuthStorage.create(join(agentDir, 'auth.json'));
  const modelRegistry = profile ? ModelRegistry.inMemory(authStorage)
    : ModelRegistry.create(authStorage, join(agentDir, 'models.json'));
  if (profile) {
    authStorage.setRuntimeApiKey(provider, taskKey || 'portal-keyless');
    // Desktop can verify an ID newer than Pi's bundled catalog. Only a custom
    // endpoint supplies its own route. Named providers keep Pi's trusted origin.
    const route = provider === 'portal-custom' ? profile
      : !modelRegistry.find(provider, modelId) && modelRegistry.getAll().find(m => m.provider === provider);
    if (route) {
      modelRegistry.registerProvider(provider, {
        baseUrl: route.baseUrl,
        // Desktop probes OpenAI via chat completions, Pi's listed models use Responses.
        api: provider === 'openai' ? 'openai-completions' : route.api,
        apiKey: 'portal-keyless',
        models: [{
          id: modelId, name: modelId, reasoning: thinkingLevel !== 'off', input: ['text', 'image'],
          cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 }, contextWindow: 128000, maxTokens: 16384,
        }],
      });
    }
  } else {
    const runtimeKey = taskKey || process.env.PORTAL_SUBAGENT_TASK_KEY;
    if (provider && provider !== 'portal-custom' && runtimeKey) {
      authStorage.setRuntimeApiKey(provider, runtimeKey);
    }
  }
  const settingsManager = SettingsManager.create(cwd, agentDir);
  const imageTools = settingsManager.getImageAutoResize() ? await import(new URL('./utils/image-resize.js', cli)) : undefined;
  const { default: portalTools, definitions } = await import(pathToFileURL(extension));
  const skillPaths = [];
  if (definitions.some(tool => tool.name === 'portal_file_read')) {
    for (const dir of ['.agents/skills', '.pi/skills']) {
      const root = join(cwd, dir);
      if (await realpath(root).catch(() => undefined) !== root) continue;
      for (const entry of await readdir(root, { withFileTypes: true })) {
        const file = join(root, entry.name, ...(entry.isDirectory() ? ['SKILL.md'] : []));
        if (file.endsWith('.md') && await realpath(file).catch(() => undefined) === file) skillPaths.push(file);
      }
    }
  }
  const skills = loadSkills({ cwd, agentDir, includeDefaults: false, skillPaths }).skills;
  const toolList = definitions.map(tool => `- ${tool.name}: ${tool.promptSnippet || tool.description}`).join('\n');
  const guidelines = definitions.flatMap(tool => tool.promptGuidelines ?? []).join('\n');
  // An explicit empty ID selects the managed gateway's default model.
  let model;
  if (modelId || (modelId === '' && profile?.heartEnv)) {
    model = provider ? modelRegistry.find(provider, modelId)
      : modelRegistry.getAll().find(model => model.id === modelId || `${model.provider}/${model.id}` === modelId);
    if (!model) throw new Error(`Configured model ${modelId} was not found`);
  }
  // Pi expects the Google API version in the base URL. Match Desktop's probe.
  if (provider === 'portal-custom' && model?.api === 'google-generative-ai') {
    const base = model.baseUrl.replace(/\/+$/, '');
    model = { ...model, baseUrl: /\/v1(?:beta|alpha)?$/.test(base) ? base : base + '/v1beta' };
  }
  const loomGateway = provider === 'portal-custom' && model?.api === 'openai-completions' &&
    /^https:\/\/101\.132\.86\.87\/llm\/[\w-]{1,128}\/v1\/?$/.test(model.baseUrl);
  const loomFlash = loomGateway && model.id === 'glm5.3flash';
  // Keep the gateway's system role even when Pi sees a reasoning model under
  // the CN alias "default". The developer role can produce tool calls as text.
  if (loomFlash || (loomGateway && profile?.heartEnv === 'cn')) {
    model = { ...model, compat: { ...model.compat, supportsDeveloperRole: false } };
  }
  let requireNativeTool = false;
  let trimToolImages = false;
  const containsToolImage = message => message.role === 'toolResult' && message.content.some(part => part.type === 'image');
  const printedProtocolTurns = new Set();
  function rememberPrintedProtocol(message) {
    if (message.role !== 'assistant' || !['stop', 'toolUse'].includes(message.stopReason)) return;
    const text = message.content.filter(part => part.type === 'text').map(part => part.text).join('').trim();
    // Some gateways print a JSON proposal followed by their native DSML closing tags.
    const body = text.replace(/(?:<\/｜DSML｜\s*(?:parameter|invoke|calls)>\s*)+$/, '').trimEnd();
    const trailer = body.endsWith(']') && /(?:^|\n)[ \t]*(\[\s*\{[\s\S]*\}\s*\])$/.exec(body)?.[1];
    let writtenCalls;
    if (trailer) {
      try { writtenCalls = JSON.parse(trailer); } catch { /* ordinary prose */ }
    }
    if (/(?:^|\n)<tool call>\s*<parameter name=[\s\S]+<\/tool call>\s*$/.test(text) || /^<tool_use_error>[\s\S]*<\/tool_use_error>$/.test(text) || writtenCalls?.length &&
        writtenCalls.every(call => {
          const name = typeof call?.function === 'string' ? call.function : call?.function?.name;
          const invocation = typeof call?.id === 'string' && call.id.startsWith('call_') ||
            (call?.type === 'function' && (call.arguments !== undefined || call.function?.arguments !== undefined));
          return typeof name === 'string' && name.length > 0 && invocation;
        })) {
      printedProtocolTurns.add(message.timestamp);
    }
  }
  let completedReply = false;
  let serialWebRecovery = false;
  const resourceLoader = new DefaultResourceLoader({
    cwd, agentDir, settingsManager,
    systemPrompt: `${systemPrompt}\n\nAvailable tools:\n${toolList || '(none)'}\n\n${guidelines}` +
      formatSkillsForPrompt(skills).replace('Use the read tool to load', 'Use portal_file_read to load'),
    noExtensions: true, noSkills: true, noPromptTemplates: true, noThemes: true,
    extensionFactories: [pi => {
      portalTools(pi, imageTools, () => session.model?.input?.includes('image') !== false);
      pi.on('tool_call', () => {
        if (session.getSteeringMessages().length) {
          return { block: true, reason: 'Skipped before execution because new user instructions are queued. Reconsider this operation with the updated request.' };
        }
      });
      pi.on('context', ({ messages }) => {
        const textOnly = session.model?.input?.includes('image') === false;
        if (!printedProtocolTurns.size && !trimToolImages && !textOnly) return;
        const latestImage = trimToolImages && messages.findLast(containsToolImage);
        return {
          messages: messages.flatMap(m => {
            if (textOnly && Array.isArray(m.content) && m.content.some(part => part.type === 'image')) {
              return [{ ...m, content: m.content.map(part => part.type === 'image'
                ? { type: 'text', text: '[Image unavailable to the current text-only model. Report any conclusions that need visual evidence.]' } : part) }];
            }
            if (latestImage && m !== latestImage && containsToolImage(m)) {
              return [{ ...m, content: m.content.map(part => part.type === 'image'
                ? { type: 'text', text: '[Earlier tool image omitted to fit the model request. The original remains in the session.]' }
                : part) }];
            }
            if (m.role !== 'assistant' || !printedProtocolTurns.has(m.timestamp)) return [m];
            // Preserve native calls and their matching receipts when a gateway also
            // echoes proposed calls in prose. Keep the original message in the log.
            if (m.content.some(part => part.type === 'toolCall')) {
              return [{ ...m, content: m.content.filter(part => part.type !== 'text') }];
            }
            return [];
          }),
        };
      });
      pi.on('before_provider_request', ({ payload }) => {
        if (loomGateway && thinkingLevel) {
          // The gateway's named levels correspond to 50, 75 and 100.
          const off = ['glm5.4', 'minimaxm4'].includes(model.id) ? 'low' : 'none';
          const effort = { off, minimal: 'low', low: 'low', medium: 'high', high: 'max', xhigh: 'max', max: 'max' };
          payload = { ...payload, reasoning_effort: effort[thinkingLevel] };
        }
        if (requireNativeTool && payload.tools?.length) {
          payload = { ...payload, tool_choice: 'required' };
          requireNativeTool = false;
        }
        if (serialWebRecovery && payload.tools?.length) return { ...payload, parallel_tool_calls: false };
        return payload;
      });
      // Each Portal task opens its own SDK session. A later prompt in the
      // saved conversation runs Pi's preflight compaction before inference.
      pi.on('session_before_compact', ({ preparation }) => {
        if (completedReply && !session.agent.hasQueuedMessages()) return { cancel: true };
        // Pi 0.65 discards the previous summary when only a split turn remains.
        // Update that summary with the prefix, keeping the same recent messages.
        if (preparation.previousSummary && preparation.isSplitTurn && !preparation.messagesToSummarize.length) {
          preparation.messagesToSummarize = preparation.turnPrefixMessages;
          preparation.turnPrefixMessages = [];
          preparation.isSplitTurn = false;
        }
      });
    }],
    agentsFilesOverride: ({ agentsFiles }) => ({
      agentsFiles: agentsFiles.filter(file => {
        const path = realpathSync(file.path);
        return path.startsWith(cwd + sep) || path.startsWith(agentDir + sep);
      }),
    }),
  });
  await resourceLoader.reload();
  const extensionError = resourceLoader.getExtensions().errors[0];
  if (extensionError) throw new Error(`Portal tool broker could not load: ${extensionError.error}`);
  const sessionManager = sessionFile ? SessionManager.open(sessionFile, undefined, cwd) : SessionManager.inMemory(cwd);
  let leaf = sessionManager.getLeafEntry();
  while (leaf?.type === 'message' && leaf.message.role === 'assistant' &&
         (leaf.message.stopReason === 'error' || leaf.message.stopReason === 'aborted') &&
         (retry || !Array.isArray(leaf.message.content) || leaf.message.content.length === 0)) {
    if (leaf.parentId) sessionManager.branch(leaf.parentId);
    else sessionManager.resetLeaf();
    leaf = sessionManager.getLeafEntry();
  }
  // Only resume a prompt actually persisted by the failed run. A failed launch
  // can leave the preceding successful task at the tip of this same session.
  const resumeRetry = retry && sessionManager.getBranch().some(entry =>
    entry.type === 'message' && entry.message.role === 'user' &&
    (typeof entry.message.content === 'string' ? entry.message.content : entry.message.content[0]?.text)?.startsWith(`# Task ${retry} (session `));
  if (provider === 'portal-custom' && model?.api === 'openai-completions') {
    const endpoint = model.baseUrl.replace(/\/$/, '') + '/chat/completions';
    const heartEnv = loomGateway && profile?.heartEnv;
    const send = globalThis.fetch;
    let rejected;
    let codec = imageTools;
    globalThis.fetch = async (target, init) => {
      if (String(target) !== endpoint || typeof init?.body !== 'string') return send(target, init);
      const original = gatewayRequestBody(init.body, heartEnv);
      const body = await fitModelRequest(original, async (image, options) => {
        codec ??= await import(new URL('./utils/image-resize.js', cli));
        return codec.resizeImage(image, options);
      }, session.messages);
      const bytes = Buffer.byteLength(body);
      if (body !== original || bytes > MODEL_BODY_LIMIT) {
        write({ type: 'model_request_budget', bytes_before: Buffer.byteLength(original), bytes_after: bytes, blocked: bytes > MODEL_BODY_LIMIT });
      }
      if (bytes > MODEL_BODY_LIMIT) return new Response('Local Pi request exceeds the 2 MiB model limit. Reduce the current prompt or tool arguments.', {
        status: 413, headers: { 'content-type': 'text/plain', 'x-should-retry': 'false' },
      });
      if (rejected?.body === body) return rejected.response.clone();
      const headers = new Headers(init.headers);
      if (heartEnv) headers.set('X-Env', heartEnv);
      if (init.body !== body) headers.delete('content-length');
      const response = await send(target, { ...init, body, headers, ...(heartEnv && { redirect: 'error' }) });
      if (response.status !== 413) return response;
      // Tell the HTTP SDK to stop retrying a rejected body. Keep the upstream
      // status and response body so the actual provider error remains visible.
      const replyHeaders = new Headers(response.headers);
      replyHeaders.set('x-should-retry', 'false');
      const reply = new Response(response.body, { status: response.status, statusText: response.statusText, headers: replyHeaders });
      rejected = { body, response: reply.clone() };
      return reply;
    };
  }
  if (recovery) {
    // The session already contains the user prompt and the assistant tool
    // request. Append only missing verified results, never another user turn.
    const messages = sessionManager.getBranch().filter(entry => entry.type === 'message').map(entry => entry.message);
    const owner = messages.findLast(message => message.role === 'user');
    const text = typeof owner?.content === 'string' ? owner.content : owner?.content[0]?.text;
    const last = messages.findLastIndex(message => message.role === 'assistant');
    const calls = messages[last]?.content.filter(part => part.type === 'toolCall') ?? [];
    const done = messages.slice(last + 1).filter(m => m.role === 'toolResult');
    const missing = calls.filter(call => !done.some(r => r.toolCallId === call.id));
    const receipts = new Map(recovery.results.map(result => [result.toolCallId, result]));
    if (!text?.startsWith('# Task ' + recovery.task + ' (session ') ||
        !missing.length || missing.length !== recovery.results.length ||
        new Set(missing.map(call => call.id)).size !== missing.length ||
        !missing.every(call => receipts.get(call.id)?.toolName === call.name))
      throw new Error('Saved Pi turn changed. Review the existing receipts before continuing.');
    // Read results stay in memory, so checkpoint order may differ from the model's call order.
    for (const call of missing)
      sessionManager.appendMessage({ ...receipts.get(call.id), role: 'toolResult', timestamp: Date.now() });
  }
  const { session } = await createAgentSession({
    cwd, agentDir, authStorage, modelRegistry, settingsManager, resourceLoader, sessionManager,
    model: provider === 'portal-custom' && model && thinkingLevel && thinkingLevel !== 'off' ? { ...model, reasoning: true } : model,
    thinkingLevel: thinkingLevel === 'max' ? 'xhigh' : thinkingLevel ?? undefined, tools: [],
  });
  if (!session.model) throw new Error('No model is available for the subagent');
  if (session.model.input?.includes('image') === false && imagePaths?.length && !resumeRetry)
    throw new Error(imageInputUnsupported);
  await session.bindExtensions({ onError: ({ error }) => write({ type: 'extension_error', error }) });

  // Each worker owns one session. Pi's compactor calls completeSimple directly,
  // bypassing agent events, and otherwise accepts even empty or truncated text.
  const { getApiProvider, registerApiProvider } = await import(new URL('../../pi-ai/dist/index.js', cli));
  const api = getApiProvider(session.model.api);
  registerApiProvider({
    ...api,
    streamSimple(...args) {
      const stream = api.streamSimple(...args);
      if (!session.isCompacting) return stream;
      const result = stream.result();
      stream.result = async () => {
        for await (const event of stream) {
          if (event.delta && (event.type === 'text_delta' || event.type === 'thinking_delta')) write({ type: 'model_progress' });
        }
        const message = await result;
        if (message.stopReason === 'length') throw new Error('The context summary reached the model output limit.');
        if (message.stopReason === 'stop' && !message.content.some(part => part.type === 'text' && part.text.trim())) {
          throw new Error('The model returned an empty context summary.');
        }
        return message;
      };
      return stream;
    },
  });

  for (const message of session.messages) rememberPrintedProtocol(message);
  const images = resumeRetry ? undefined : await loadImages(imagePaths);

  let stopping = false;
  let finished = false;
  let ended = false;
  let expectContinuation = false;
  let turn;
  let modelError;
  let compactionError;
  let failedTools;
  let repeatedToolError;
  let incompleteTurn;
  let pendingWebCalls = 0;
  let oversizedWebBatch = false;
  let successfulCalls = 0;
  let callsAtProtocolRetry = -1;
  const savedFiles = new Map();
  const settle = () => setImmediate(() => {
    if (ended && (stopping || (!expectContinuation && !session.isRetrying && !session.isCompacting && !session.isStreaming))) turn.resolve();
  });
  const unsubscribe = session.subscribe(event => {
    // User input stays in the SDK session. Tool output has its own execution event.
    if ((event.type === 'message_start' || event.type === 'message_end') && event.message.role !== 'assistant') return;
    if (event.type === 'message_start') pendingWebCalls = 0;
    if (event.type === 'message_end') {
      // A gateway may echo the API key in a rejection. Pi persists this same
      // message after notifying listeners, before Portal records the failure.
      if (event.message.errorMessage) event.message.errorMessage = redactError(event.message.errorMessage);
      rememberPrintedProtocol(event.message);
    }
    if (event.type === 'message_update') {
      const update = event.assistantMessageEvent;
      // Completed call arguments in an unfinished model response have not run.
      // The affected server streamed 86–318 proposals and disconnected without executing one.
      if (provider === 'portal-custom' && session.model.api === 'openai-completions' &&
          update?.type === 'toolcall_end' && webLookups.has(update.toolCall.name) &&
          ++pendingWebCalls === 16) {
        oversizedWebBatch = true;
        session.agent.abort();
      }
      // Forward visible text and count private reasoning and tool arguments as
      // model progress without copying either into the task trace.
      if (update?.delta) {
        if (update.type === 'text_delta') write({ type: event.type, assistantMessageEvent: { type: update.type, delta: update.delta } });
        else if (update.type === 'thinking_delta' || update.type === 'toolcall_delta') write({ type: 'model_progress' });
      }
      return;
    }
    if (event.type === 'agent_start') {
      // prompt() proceeds after preflight compaction, even if it was aborted.
      if (stopping || compactionError) session.agent.abort();
      ended = false;
      completedReply = false;
      expectContinuation = false;
      modelError = undefined;
      incompleteTurn = undefined;
    }
    if (event.type === 'tool_execution_end' && !event.isError) {
      successfulCalls++;
      const file = event.result.details?.saved_file;
      if (file) savedFiles.set(file.path, file);
    }
    if (event.type === 'turn_end') {
      // Compare complete failed turns, ignoring fresh call IDs. Keep only references
      // to the last batch's arguments and errors, never copies of tool output.
      if (event.toolResults.length && event.toolResults.every(result => result.isError)) {
        const batch = [
          event.message.content.filter(part => part.type === 'toolCall').map(call => [call.name, call.arguments]),
          event.toolResults.map(result => [result.toolName, result.content]),
        ];
        const count = isDeepStrictEqual(failedTools?.batch, batch) ? failedTools.count + 1 : 1;
        failedTools = { batch, count };
        if (count === 3) {
          const names = [...new Set(event.toolResults.map(result => result.toolName))].join('、');
          repeatedToolError = `工具 ${names} 连续 3 轮以相同参数调用并返回相同错误。请查看工具记录，修正参数或执行环境后重试。`;
          session.agent.abort();
        }
      } else failedTools = undefined;
    }
    if (event.type === 'agent_end') {
      ended = true;
      const last = event.messages.at(-1);
      completedReply = last?.stopReason === 'stop';
      if (last?.role === 'assistant' && last.stopReason === 'length') incompleteTurn = 'provider_output_length';
      if (completedReply) {
        if (printedProtocolTurns.has(last.timestamp)) {
          incompleteTurn = 'provider_tool_protocol_text';
          completedReply = false;
        }
      }
      modelError = last?.stopReason === 'error' ? last.errorMessage : undefined;
      if (/^413\b/.test(modelError ?? '') && !modelError.includes('Local Pi request') && session.messages.filter(containsToolImage).length > 1) {
        incompleteTurn = 'provider_image_history_size';
      }
    }
    if (event.type === 'compaction_end') {
      if (event.errorMessage) event.errorMessage = redactError(event.errorMessage);
      compactionError = event.errorMessage;
      // Pi can flag overflow from the usage of an already successful reply.
      // Its scheduled continue() only runs from an unfinished turn or queued input.
      const last = session.messages.at(-1);
      expectContinuation = !!event.result && (session.agent.hasQueuedMessages() ||
        (event.willRetry && last && (last.role !== 'assistant' || last.stopReason === 'error')));
    }
    if (['agent_end', 'compaction_end', 'auto_retry_end'].includes(event.type)) settle();
    // Portal already has the assistant messages and tool receipts. The SDK repeats them
    // at turn_end and repeats the whole run at agent_end.
    write(event.type === 'turn_end' || event.type === 'agent_end' ? { type: event.type } : event);
  });
  input.on('line', async line => {
    const { id, type, message, images: attached } = JSON.parse(line);
    try {
      if (type === 'abort') {
        stopping = true;
        session.abortCompaction();
        await session.abort();
        settle();
        return;
      }
      if (stopping || finished || repeatedToolError || (!session.isStreaming && !session.isRetrying && !session.isCompacting && !expectContinuation)) {
        throw new Error('The subagent is between turns or its turn has ended');
      }
      if (attached?.length && session.model?.input?.includes('image') === false) throw new Error(imageInputUnsupported);
      await (type === 'follow_up' ? session.followUp(message, attached) : session.steer(message, attached));
      failedTools = undefined;
      write({ type: 'control_result', id });
    } catch (error) {
      write({ type: 'control_result', id, error: error.message });
    }
  });
  const instruction = resumeRetry
    ? prompt.slice(0, prompt.indexOf('\n\n')) + '\n\nResume the interrupted task above using its existing instructions and tool results.'
    : prompt;
  async function promptAndSettle(message, images) {
    ended = false;
    turn = Promise.withResolvers();
    await session.prompt(message, { images });
    await turn.promise;
  }
  if (recovery) {
    turn = Promise.withResolvers();
    await session.agent.continue();
    await turn.promise;
  } else await promptAndSettle(instruction, images);
  // The same task can first encounter a runaway web batch and later a
  // provider repetition stop. Recover once per cause, within its original deadline.
  const recoveredCauses = new Set();
  while (!stopping && !compactionError && !repeatedToolError) {
    const cause = oversizedWebBatch ? 'unexecuted_web_batch' : incompleteTurn ?? (
      /exact token repetition/i.test(modelError ?? '') ? 'provider_token_repetition' : undefined);
    if (!cause) break;
    if (cause === 'provider_tool_protocol_text') {
      // A real tool can succeed between two malformed replies. Continue from its
      // receipt within the task budget, but stop if resubmission made no progress.
      if (callsAtProtocolRetry === successfulCalls) break;
      callsAtProtocolRetry = successfulCalls;
      requireNativeTool = loomFlash && definitions.length > 0;
    } else {
      if (recoveredCauses.has(cause)) break;
      recoveredCauses.add(cause);
    }
    write({ type: 'model_recovery', reason: cause });
    if (cause === 'provider_image_history_size') trimToolImages = true;
    if (oversizedWebBatch) {
      serialWebRecovery = true;
      // Some self-hosted servers accept parallel_tool_calls=false but keep streaming
      // new calls. Commit a bounded prefix of complete read-only lookups through Pi's
      // normal tool validator and Portal executor; never commit partial mutations.
      const streamModel = session.agent.streamFn;
      session.agent.streamFn = async (model, context, options) => {
        const controller = new AbortController();
        const signal = AbortSignal.any([options.signal, controller.signal]);
        const upstream = await streamModel(model, context, { ...options, signal });
        let committed;
        return {
          result: () => committed ?? upstream.result(),
          async *[Symbol.asyncIterator]() {
            let prefix;
            let rawArgs = '';
            let canSplit = true;
            const searches = new Set();
            for await (const event of upstream) {
              if (event.type === 'toolcall_start') {
                rawArgs = '';
                const next = event.partial.content[event.contentIndex]?.name;
                if (prefix && (!canSplit || searches.size === 0 || searches.size >= 3 || next !== 'web_search') && !signal.aborted) {
                  committed = prefix;
                  controller.abort();
                  write({ type: 'web_batch_split', tool: committed.content.at(-1).name });
                  yield { type: 'done', reason: 'toolUse', message: committed };
                  return;
                }
              }
              if (event.type === 'toolcall_delta' && canSplit) rawArgs += event.delta;
              if (event.type === 'toolcall_end' && canSplit) {
                let args;
                try { args = JSON.parse(rawArgs); } catch { /* wait for the provider's finish */ }
                const key = JSON.stringify(args);
                if (!webLookups.has(event.toolCall.name) || !args || Array.isArray(args) || typeof args !== 'object' || searches.has(key)) {
                  canSplit = false;
                  if (!searches.has(key)) prefix = undefined;
                } else {
                  if (event.toolCall.name === 'web_search') searches.add(key);
                  const content = structuredClone(event.partial.content.slice(0, event.contentIndex));
                  content.push({ ...event.toolCall, arguments: args });
                  prefix = { ...event.partial, content, stopReason: 'toolUse' };
                }
              }
              yield event;
            }
          },
        };
      };
    }
    oversizedWebBatch = false;
    await promptAndSettle('Resume from confirmed results and follow the latest user instructions after a model generation error. ' +
      (cause === 'unexecuted_web_batch'
        ? 'The previous stream generated a large batch of unexecuted web calls. Request only the next necessary lookup, then inspect its result before proceeding. '
        : cause === 'provider_tool_protocol_text'
        ? 'The previous reply printed tool protocol or a tool error as text. No operation was executed by that reply. Use the declared tool schema and confirmed receipts to finish the assignment. '
        : cause === 'provider_image_history_size'
        ? 'The model endpoint rejected the request size. Earlier tool images have been omitted from this request. Use the latest image and existing tool receipts to finish the task. '
        : cause === 'provider_output_length'
        ? 'The provider exhausted its output allowance before completing the turn. Use the evidence already collected. Produce the requested deliverable concisely now, marking unresolved findings. '
        : 'The provider stopped a repetitive generation. Use the evidence already available and take one concise next step toward delivery. ') +
      'Confirmed file saves in this task: ' + JSON.stringify([...savedFiles.values()]) +
      '. Check what remains against the updated request. Preserve completed work. Verify the outcome of any ambiguous side effect before acting again. ' +
      'If the requested deliverable is ready, give a short final handoff with its actual path. Identify any unfinished work accurately.');
    if (!stopping && serialWebRecovery && /parallel_tool_calls/i.test(modelError ?? '') &&
        /unsupported|not supported|unknown|unrecognized|not permitted|not allowed|extra inputs/i.test(modelError)) {
      // Some compatible endpoints reject this optional protocol field before generation.
      serialWebRecovery = false;
      await promptAndSettle('Continue the same task one operation at a time using its existing evidence.');
    }
  }
  if (compactionError && !stopping) write({ type: 'error', message: compactionError });
  if (repeatedToolError && !stopping) write({ type: 'error', message: repeatedToolError });
  if (oversizedWebBatch && !stopping) write({ type: 'error', message: 'The model again streamed an oversized batch of unexecuted web calls during serial recovery.' });
  if (incompleteTurn === 'provider_tool_protocol_text' && !stopping) write({ type: 'error', discard_final_text: true, message: 'The model returned tool protocol as final text again. The requested operation was not confirmed.' });
  if (incompleteTurn === 'provider_output_length' && !stopping) write({ type: 'error', message: 'The model reached its output limit again before completing the task.' });
  finished = true;
  unsubscribe();
  session.dispose();
} catch (error) {
  write({ type: 'error', message: redactError(error.message) });
  process.exitCode = 1;
} finally {
  input.close();
  process.stdin.pause();
  await new Promise(resolve => process.stdout.write('', resolve));
}
