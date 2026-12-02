import { readFile } from 'node:fs/promises';
import { join, extname } from 'node:path';
import { createInterface } from 'node:readline';
import { pathToFileURL } from 'node:url';
import { once } from 'node:events';

const input = createInterface({ input: process.stdin, crlfDelay: Infinity });
// The stdin pipe is owned by Portal. Its EOF also arrives on an abrupt Portal exit.
process.stdin.once('end', () => process.exit(1));
const write = event => process.stdout.write(JSON.stringify(event) + '\n');

try {
  const [line] = await once(input, 'line');
  const { prompt, systemPrompt, provider, modelId, thinkingLevel, extension, sessionFile, imagePaths } = JSON.parse(line);
  const { AuthStorage, ModelRegistry, SettingsManager, DefaultResourceLoader, SessionManager, createAgentSession } =
    await import(new URL('./index.js', pathToFileURL(process.argv[1])));
  const cwd = process.cwd();
  const agentDir = process.env.PI_CODING_AGENT_DIR;
  const authStorage = AuthStorage.create(join(agentDir, 'auth.json'));
  if (provider && provider !== 'portal-custom' && process.env.PORTAL_SUBAGENT_TASK_KEY) {
    authStorage.setRuntimeApiKey(provider, process.env.PORTAL_SUBAGENT_TASK_KEY);
  }
  const modelRegistry = ModelRegistry.create(authStorage, join(agentDir, 'models.json'));
  const settingsManager = SettingsManager.create(cwd, agentDir);
  const resourceLoader = new DefaultResourceLoader({
    cwd, agentDir, settingsManager, appendSystemPrompt: systemPrompt,
    noExtensions: true, noSkills: true, noPromptTemplates: true, additionalExtensionPaths: [extension],
  });
  await resourceLoader.reload();
  const extensionError = resourceLoader.getExtensions().errors[0];
  if (extensionError) throw new Error(`Portal tool broker could not load: ${extensionError.error}`);
  const model = modelId && (provider ? modelRegistry.find(provider, modelId)
    : modelRegistry.getAll().find(model => model.id === modelId || `${model.provider}/${model.id}` === modelId));
  if (modelId && !model) throw new Error(`Configured model ${modelId} was not found`);
  const sessionManager = sessionFile ? SessionManager.open(sessionFile, undefined, cwd) : SessionManager.inMemory(cwd);
  const { session } = await createAgentSession({
    cwd, agentDir, authStorage, modelRegistry, settingsManager, resourceLoader, sessionManager,
    model, thinkingLevel: thinkingLevel ?? undefined, tools: [],
  });
  if (!session.model) throw new Error('No model is available for the subagent');
  await session.bindExtensions({ onError: ({ error }) => write({ type: 'extension_error', error }) });

  const imageTypes = { '.jpg': 'image/jpeg', '.png': 'image/png', '.gif': 'image/gif', '.webp': 'image/webp' };
  const images = await Promise.all(imagePaths.map(async path => ({
    type: 'image', data: (await readFile(path)).toString('base64'), mimeType: imageTypes[extname(path)],
  })));

  let stopping = false;
  let active = false;
  let ended = false;
  let endTurn;
  let turnEnded = new Promise(resolve => { endTurn = resolve; });
  const unsubscribe = session.subscribe(event => {
    if (event.type === 'message_update') {
      const update = event.assistantMessageEvent;
      // Pi also sends cumulative message snapshots on every delta. Portal
      // needs only visible text here and receives the full message at the end.
      if (update?.type === 'text_delta') write({ type: event.type, assistantMessageEvent: { type: update.type, delta: update.delta } });
      return;
    }
    if (event.type === 'agent_start') {
      active = true;
      if (ended) turnEnded = new Promise(resolve => { endTurn = resolve; });
      ended = false;
    }
    if (event.type === 'agent_end') {
      active = false;
      ended = true;
      endTurn();
    }
    write(event);
  });
  input.on('line', async line => {
    const { id, type, message } = JSON.parse(line);
    try {
      if (type === 'abort') {
        stopping = true;
        session.abortCompaction();
        await session.abort();
        return;
      }
      if (stopping || !active) throw new Error('The subagent is between turns or its turn has ended');
      await (type === 'follow_up' ? session.followUp(message) : session.steer(message));
      write({ type: 'control_result', id });
    } catch (error) {
      write({ type: 'control_result', id, error: error.message });
    }
  });
  await session.prompt(prompt, { images });
  await turnEnded;
  unsubscribe();
  session.dispose();
} catch (error) {
  write({ type: 'error', message: error.message });
  process.exitCode = 1;
} finally {
  input.close();
  process.stdin.pause();
}
