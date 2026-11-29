// S4d: what is left of a task when Portal is killed with SIGKILL under a real pi, and what the next Portal says of it.
//
//   PI_BINARY=/path/to/node_modules/.bin/pi node scripts/s4d-real-pi-experiment.mjs [A|S|N|R|P|Q|D]
//   HEART_PORTAL_BINARY=/path/to/heart-portal  (default: target/release/heart-portal of this checkout)
//
// The pi is the real one (@mariozechner/pi-coding-agent, the version Portal pins), installed somewhere of the
// caller's choosing; it is run by Portal the way Portal runs it, with Portal's tool bridge as its only tools. The
// model behind it is not real: a local server that speaks the OpenAI chat-completions stream and answers by a
// script, so that no key is used and every run asks for the same tool calls. Nothing else is a stand-in for the
// processes that are read: Portal is a binary built from a checkout, and the tools are what its portal_exec starts.
//
// What the scripted model asks for, by scenario:
//   A  a background portal_exec that forks a grandchild into a session of its own (detached) and stays, then a
//      foreground `sleep 600`. Portal is killed while pi waits for the foreground call.
//   S  only the foreground `sleep 600`. Nothing leaves its group.
//   N  nothing. Portal is killed while pi waits for the model's first answer, which comes 45 seconds later.
//   R  as A, but after Portal is gone the model goes on asking for a tool on every turn instead of giving up.
//   P  no tool bridge (`inherit_model = false`, full access): pi runs its own `bash` tool, and the model asks it
//      for the command that forks the detached grandchild and stays. Portal is killed while pi waits for it.
//   Q  as P, with a command that forks nothing: it is silent for 8 seconds, writes one line, and then is a
//      `sleep 600`. Portal is killed while it is silent, so the line comes to a pi whose Portal is gone.
//   D  through the tool bridge again: one foreground portal_exec that sleeps 20 seconds, then forks a grandchild
//      into a session of its own and ends. Portal is killed while it sleeps, so the grandchild leaves a group
//      that is on the ledger after Portal is gone, and the group's leader ends by itself before the restart.
//
// Then, 0, 5, 30 and 120 seconds after the kill: whether pi's group leader is there, what is in pi's group, what is
// in each group on the task's ledger row (`tool_groups`), and what the task started that is in none of them. Then
// the same Portal is started again over the same state directory, and the row's `side_effects_may_remain` is put
// next to what is really still running.
//
// Portal gets an environment written out here, with HOME in the temporary directory, and is started the way the
// desktop starts it (client-managed, supervised, an explicit config). The interpreters such a Portal insists on are
// a stand-in directory whose `node` is a link to the node that runs this script (pi needs one). Everything is on
// loopback and under one temporary directory. At the end only processes this script saw Portal start (same PID,
// same start time, same command) or that carry the temporary directory in their command line are killed.
//
// The last line is `RESULT <json>`: the readings, for a table. Exit code 0 when the run got to its end.
import { spawn, spawnSync } from 'node:child_process';
import { createHash, randomUUID } from 'node:crypto';
import { once } from 'node:events';
import { existsSync } from 'node:fs';
import { mkdir, mkdtemp, readFile, realpath, rm, symlink, writeFile } from 'node:fs/promises';
import { createServer } from 'node:http';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const repo = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const binary = path.resolve(process.env.HEART_PORTAL_BINARY || path.join(repo, 'target', 'release', 'heart-portal'));
const piBinary = process.env.PI_BINARY ? path.resolve(process.env.PI_BINARY) : '';
const scenario = (process.argv[2] || 'A').toUpperCase();
const installed = path.join(os.userInfo().homedir, '.heart-portal');
const being = 'fixture';
const loomToken = 's4d-real-pi-experiment';
const moments = (process.env.S4D_MOMENTS || '0,5,30,120').split(',').map(Number);

const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));
const until = async (met, what, ms = 60_000, every = 100) => {
  for (const end = Date.now() + ms; !(await met());) {
    if (Date.now() > end) throw new Error(`still waiting for ${what}`);
    await sleep(every);
  }
};
/** The process table: every process that has not exited, with when it started. */
const processes = () => spawnSync('/bin/ps', ['-axo', 'pid=,pgid=,ppid=,stat=,lstart=,command='], { encoding: 'utf8', maxBuffer: 64 << 20 }).stdout.split('\n')
  .map(row => /^\s*(\d+)\s+(\d+)\s+(\d+)\s+(\S+)\s+(\S+\s+\S+\s+\S+\s+\S+\s+\S+)\s+(.*)$/.exec(row)).filter(row => row && !row[4].startsWith('Z'))
  .map(([, pid, pgid, ppid, , lstart, command]) => ({ pid: Number(pid), pgid: Number(pgid), ppid: Number(ppid), lstart: lstart.replace(/\s+/g, ' '), command }));
const show = rows => rows.length ? rows.map(row => `      ${String(row.pid).padStart(6)} ${String(row.pgid).padStart(6)} ${String(row.ppid).padStart(6)}  ${row.lstart}  ${row.command.slice(0, 150)}`).join('\n') : '      （没有）';

let root, portal, heart, model, diagnostics = '', finished = false;
const sockets = new Set();
const result = { scenario, binary, moments: {}, reconcile: null };
/** What Portal started for the task, as seen just before the kill: the only processes this script will ever signal. */
let tracked = [];
const alive = table => tracked.filter(known => table.some(row => row.pid === known.pid && row.lstart === known.lstart));
try {
  if (!['A', 'S', 'N', 'R', 'P', 'Q', 'D'].includes(scenario)) throw new Error(`unknown scenario ${scenario}`);
  if (!existsSync(binary)) throw new Error(`no Portal binary at ${binary}`);
  if ((await realpath(binary)).startsWith(installed + path.sep)) throw new Error(`${binary} is the installed Portal; this script only runs a build of a checkout`);
  if (!piBinary || !existsSync(piBinary)) throw new Error('PI_BINARY must name a real pi (node_modules/.bin/pi of @mariozechner/pi-coding-agent)');
  if ((await realpath(piBinary)).startsWith(installed + path.sep)) throw new Error('PI_BINARY is under the installed Portal; install one elsewhere');
  root = await realpath(await mkdtemp('/tmp/s4d-exp-'));
  const [home, profile, state, workspace, runtime] = ['home', 'profile', 'state', 'workspace', 'runtime'].map(name => path.join(root, name));
  for (const directory of [home, profile, workspace, path.join(workspace, 'proj'), path.join(runtime, 'bin')]) await mkdir(directory, { recursive: true });
  await writeFile(path.join(runtime, 'bin', 'python3'), '');
  await symlink(process.execPath, path.join(runtime, 'bin', 'node'));
  await writeFile(path.join(runtime, 'runtime.json'), JSON.stringify({ schema: 1, platform: process.platform, arch: process.arch,
    python: { version: '0', path: 'bin/python3' }, node: { version: process.versions.node, path: 'bin/node' } }));
  if (path.basename(binary) !== 'heart-portal') throw new Error('the Portal binary must be named heart-portal: under another name it never says it is ready');
  const version = spawnSync(process.execPath, [await realpath(piBinary), '--version'], { encoding: 'utf8', env: { HOME: home, PATH: '/usr/bin:/bin' } });
  const piVersion = (version.stdout.trim() || version.stderr.trim()).split('\n').at(-1);
  result.pi = piVersion;
  result.binary_sha256 = createHash('sha256').update(await readFile(binary)).digest('hex').slice(0, 12);
  console.log(`══ 场景 ${scenario} ══`);
  console.log(`门户二进制 ${binary}（sha256 ${result.binary_sha256}…）`);
  console.log(`真 pi：${await realpath(piBinary)}，版本 ${piVersion}`);
  console.log(`临时目录 ${root}`);

  // ── The tool that leaves its group: it forks a grandchild into a session of its own and stays as its parent. ──
  const forker = path.join(root, 'fork-detached.pl');
  await writeFile(forker, `use POSIX;
my $pid = fork();
if ($pid == 0) {
  POSIX::setsid();
  open(STDIN, '<', '/dev/null'); open(STDOUT, '>', '/dev/null'); open(STDERR, '>', '/dev/null');
  exec('/bin/sleep', '3600');
}
open(my $out, '>', "$ARGV[0]/detached.pid"); print $out $pid; close($out);
print "detached $pid\\n";
exec('/bin/sleep', '600');
`);
  // ── The same, for a tool that ends once it has: nothing stays as the grandchild's parent. ──
  const lateForker = path.join(root, 'fork-detached-and-end.pl');
  await writeFile(lateForker, `use POSIX;
my $pid = fork();
if ($pid == 0) {
  POSIX::setsid();
  open(STDIN, '<', '/dev/null'); open(STDOUT, '>', '/dev/null'); open(STDERR, '>', '/dev/null');
  exec('/bin/sleep', '3600');
}
open(my $out, '>', "$ARGV[0]/detached.pid"); print $out $pid; close($out);
`);
  const detachedPid = async () => Number(await readFile(path.join(root, 'detached.pid'), 'utf8').catch(() => ''));

  // ── The model: a script, spoken as an OpenAI chat-completions stream. ──
  let releaseModel, turnsAnswered = 0, turnsAsked = 0, portalGone = false;
  const released = new Promise(resolve => { releaseModel = resolve; });
  const toolCall = (name, args) => ({ tool_calls: [{ index: 0, id: `call_${randomUUID().slice(0, 8)}`, type: 'function', function: { name, arguments: JSON.stringify(args) } }] });
  const answerFor = async turn => {
    const background = toolCall('portal_exec', { command: `/usr/bin/perl ${forker} ${root}`, background: true });
    const foreground = toolCall('portal_exec', { command: '/bin/sleep 600', timeout_secs: 300 });
    const giveUp = { content: '工具调不通，先停在这里。' };
    if (scenario === 'N') { await released; return giveUp; }
    if (scenario === 'S') return turn === 0 ? foreground : giveUp;
    if (scenario === 'D') return turn === 0 ? toolCall('portal_exec', { command: `/bin/sleep 20; /usr/bin/perl ${lateForker} ${root}`, timeout_secs: 300 }) : giveUp;
    if (scenario === 'P') return turn === 0 ? toolCall('bash', { command: `/usr/bin/perl ${forker} ${root}` }) : giveUp;
    if (scenario === 'Q') return turn === 0 ? toolCall('bash', { command: `echo $$ > ${root}/tool.pid; sleep 8; echo late; exec /bin/sleep 600` }) : giveUp;
    if (turn === 0) return background;
    if (turn === 1) return foreground;
    if (scenario === 'R' && turn < 60) { await sleep(2000); return toolCall('portal_exec', { command: `echo retry-${turn}` }); }
    return giveUp;
  };
  const modelLog = [];
  model = createServer(async (request, response) => {
    let raw = '';
    for await (const chunk of request) raw += chunk;
    if (request.method !== 'POST' || !request.url.endsWith('/chat/completions')) { response.writeHead(404).end('{}'); return; }
    const body = JSON.parse(raw);
    const turn = body.messages.filter(message => message.role === 'assistant').length;
    turnsAsked++;
    modelLog.push({ at: Date.now(), turn, portalGone, last: body.messages.at(-1)?.role, lastText: JSON.stringify(body.messages.at(-1)?.content ?? '').slice(0, 160) });
    const delta = await answerFor(turn);
    const chunk = payload => `data: ${JSON.stringify({ id: 'chatcmpl-s4d', object: 'chat.completion.chunk', created: Math.floor(Date.now() / 1000), model: body.model, ...payload })}\n\n`;
    response.writeHead(200, { 'Content-Type': 'text/event-stream', 'Cache-Control': 'no-cache' });
    response.write(chunk({ choices: [{ index: 0, delta: { role: 'assistant', ...delta }, finish_reason: null }] }));
    response.write(chunk({ choices: [{ index: 0, delta: {}, finish_reason: delta.tool_calls ? 'tool_calls' : 'stop' }] }));
    response.write(chunk({ choices: [], usage: { prompt_tokens: 100, completion_tokens: 10, total_tokens: 110 } }));
    response.end('data: [DONE]\n\n');
    turnsAnswered++;
  });
  model.on('clientError', () => {});
  await new Promise(resolve => model.listen(0, '127.0.0.1', resolve));

  // ── The Heart: it takes callbacks and the relay handshake. ──
  const callbacks = [];
  heart = createServer(async (request, response) => {
    let raw = '';
    for await (const chunk of request) raw += chunk;
    const url = new URL(request.url, 'http://heart');
    if (request.method !== 'POST' || url.pathname !== `/${being}/api/callback`) { response.writeHead(404).end(); return; }
    callbacks.push({ at: Date.now(), body: JSON.parse(raw) });
    response.writeHead(202, { 'Content-Type': 'application/json' }).end('{}');
  });
  heart.on('upgrade', (request, socket) => {
    const accept = createHash('sha1').update(request.headers['sec-websocket-key'] + '258EAFA5-E914-47DA-95CA-C5AB0DC85B11').digest('base64');
    socket.write(`HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: ${accept}\r\n\r\n`);
    sockets.add(socket);
    socket.on('close', () => sockets.delete(socket));
    socket.on('end', () => socket.destroy());
    socket.on('error', () => {});
    const send = (opcode, payload) => {
      const body = Buffer.from(payload);
      socket.write(Buffer.concat([body.length < 126 ? Buffer.from([0x80 | opcode, body.length]) : Buffer.from([0x80 | opcode, 126, body.length >> 8, body.length & 255]), body]));
    };
    let buffered = Buffer.alloc(0), greeted = false;
    socket.on('data', chunk => {
      buffered = Buffer.concat([buffered, chunk]);
      for (;;) {
        if (buffered.length < 2) return;
        let size = buffered[1] & 127, at = 2;
        if (size === 126) { if (buffered.length < 4) return; size = buffered.readUInt16BE(2); at = 4; }
        else if (size === 127) { if (buffered.length < 10) return; size = Number(buffered.readBigUInt64BE(2)); at = 10; }
        const masked = buffered[1] & 128;
        if (buffered.length < at + (masked ? 4 : 0) + size) return;
        const payload = Buffer.from(buffered.subarray(at + (masked ? 4 : 0), at + (masked ? 4 : 0) + size));
        if (masked) for (let index = 0; index < size; index++) payload[index] ^= buffered[at + index % 4];
        const opcode = buffered[0] & 15;
        buffered = buffered.subarray(at + (masked ? 4 : 0) + size);
        if (opcode === 9) send(10, payload);
        else if (opcode === 8) socket.end();
        else if (opcode !== 1) continue;
        else if (!greeted) { greeted = true; send(1, JSON.stringify({ ok: true, relay_keepalive: 'text-v1' })); }
        else if (JSON.parse(payload).type === 'keepalive') send(1, JSON.stringify({ type: 'keepalive_ack' }));
      }
    });
  });
  await new Promise(resolve => heart.listen(0, '127.0.0.1', resolve));
  const link = `http://127.0.0.1:${heart.address().port}/${being}/?token=${loomToken}`;

  // ── Portal, started the same way both times. ──
  const configFile = path.join(root, 'portal.toml');
  const quoted = JSON.stringify;
  await writeFile(configFile, `name = "s4d-real-pi-experiment"
workspace = ${quoted(workspace)}
bind = "127.0.0.1:0"
kits_enabled = false

[tools]
custom_tools_enabled = false

[subagent]
enabled = true
auto_install = false
inherit_model = ${!['P', 'Q'].includes(scenario)}
state_dir = ${quoted(state)}
command = [${quoted(piBinary)}]

[subagent.model]
provider = "portal-custom"
api = "openai-completions"
base_url = "http://127.0.0.1:${model.address().port}/v1"
model = "s4d-scripted"
thinking = "off"
api_key = "sk-local-s4d-not-a-key"
`);
  const published = name => readFile(path.join(profile, name), 'utf8').then(JSON.parse).catch(() => null);
  const startPortal = async () => {
    const nonce = randomUUID();
    const child = spawn(binary, ['--config', configFile], { cwd: root, stdio: ['ignore', 'pipe', 'pipe'], env: {
      HOME: home, PATH: '/usr/bin:/bin', HEART_PORTAL_CLIENT_MANAGED: '1', HEART_PORTAL_SUPERVISED: '1',
      HEART_PORTAL_CLIENT_FILE: path.join(profile, '.portal-client.json'), HEART_PORTAL_READY_FILE: path.join(profile, '.portal-ready.json'),
      HEART_PORTAL_READY_NONCE: nonce, HEART_PORTAL_RUNTIME_DIR: runtime, PORTAL_CONNECT_LINK: link } });
    for (const stream of [child.stdout, child.stderr]) stream.on('data', text => { diagnostics = (diagnostics + text).slice(-8000); });
    portal = child;
    await until(async () => {
      if (child.exitCode !== null || child.signalCode !== null) throw new Error(`Portal exited with ${child.exitCode ?? child.signalCode}`);
      return (await published('.portal-ready.json'))?.nonce === nonce && (await published('.portal-work.json'))?.nonce === nonce && sockets.size === 1;
    }, 'Portal to be ready');
    return child;
  };
  const row = async id => JSON.parse(await readFile(path.join(state, 'ledger.json'), 'utf8')).tasks.find(entry => entry.task_id === id);
  const openInInstalled = pid => spawnSync('/usr/sbin/lsof', ['-p', String(pid), '-Fn'], { encoding: 'utf8' }).stdout.split('\n').filter(line => line.startsWith('n' + installed)).length;

  const first = await startPortal();
  const opened = [openInInstalled(first.pid)];
  const capability = await published('.portal-work.json');
  const response = await fetch(`http://127.0.0.1:${capability.port}/api/subagent/tasks`, { method: 'POST',
    headers: { 'Content-Type': 'application/json', Authorization: `Bearer ${capability.token}` },
    body: JSON.stringify({ brief: '按模型说的调工具，然后等它跑完。', workdir: path.join(workspace, 'proj'), scene_id: 'desktop-main' }) });
  if (!response.ok) throw new Error(`Portal refused the task (HTTP ${response.status}): ${await response.text()}`);
  const taskId = (await response.json()).task_id;
  const wanted = { A: 2, R: 2, S: 1, N: 0, P: 0, Q: 0, D: 1 }[scenario], forks = ['A', 'R', 'P'].includes(scenario);
  await until(async () => {
    const entry = await row(taskId);
    if (entry && entry.status !== 'running') throw new Error(`the task ended before the kill: ${JSON.stringify(entry)}`);
    return entry?.process_group && (entry.tool_groups?.length ?? 0) === wanted && turnsAsked >= Math.max(1, wanted) && (!forks || await detachedPid()) && (scenario !== 'Q' || existsSync(path.join(root, 'tool.pid')));
  }, 'pi to be up and its tools to be running', 90_000);
  await sleep(scenario === 'Q' ? 500 : 1500);

  const before = await row(taskId);
  const piGroup = before.process_group, toolGroups = (before.tool_groups || []).map(group => group.pgid);
  const detached = await detachedPid();
  {
    // Everything Portal started, and what those started: by parentage, while the parents are all still there.
    const table = processes();
    const mine = new Set([first.pid]);
    for (let grew = true; grew;) { grew = false; for (const entry of table) if (mine.has(entry.ppid) && !mine.has(entry.pid)) { mine.add(entry.pid); grew = true; } }
    mine.delete(first.pid);
    if (detached) mine.add(detached);
    tracked = table.filter(entry => mine.has(entry.pid));
  }
  console.log(`\n任务 ${taskId}，门户进程 ${first.pid}`);
  console.log(`账本这一行（kill 之前）：${JSON.stringify({ status: before.status, process_group: before.process_group, process_started: before.process_started, tools_outside_group: before.tools_outside_group, tool_groups: before.tool_groups })}`);
  console.log(`门户为这件任务起的进程（kill 之前，按父子关系找出来的 ${tracked.length} 个${detached ? `，其中 detached 孙进程 ${detached}` : ''}）：`);
  console.log(`         pid   pgid   ppid  lstart                    command`);
  console.log(show(tracked));
  result.task = taskId;
  result.before = { process_group: piGroup, tool_groups: toolGroups, tools_outside_group: before.tools_outside_group, tracked: tracked.length, detached };

  // ── SIGKILL to this script's own Portal: its PID and its command line are read back first. ──
  const self = processes().find(entry => entry.pid === first.pid);
  if (!self || !self.command.includes(binary) || !self.command.includes(configFile)) throw new Error(`pid ${first.pid} is not this script's Portal: ${self?.command}`);
  console.log(`\n══ kill -9 ${first.pid}（核对过命令行：${self.command.slice(0, 120)}）══`);
  const exited = once(first, 'exit');
  first.kill('SIGKILL');
  await exited;
  portalGone = true;
  const killedAt = Date.now();
  if (scenario === 'N') setTimeout(releaseModel, 45_000);
  let lateDetached = 0;
  for (const moment of moments) {
    await sleep(Math.max(0, killedAt + moment * 1000 - Date.now()));
    const table = processes();
    // D: the grandchild is born after the kill. It is the PID the tool wrote down, and is taken for the task's
    // only if it is the `sleep 3600` that tool starts and started after the kill.
    if (!lateDetached && scenario === 'D') lateDetached = await detachedPid();
    const late = lateDetached ? table.find(entry => entry.pid === lateDetached && entry.command === '/bin/sleep 3600' && Date.parse(entry.lstart) >= killedAt - 1000) : null;
    if (late && !tracked.some(known => known.pid === late.pid)) tracked.push(late);
    const leader = table.find(entry => entry.pid === piGroup && tracked.some(known => known.pid === entry.pid && known.lstart === entry.lstart));
    const inPi = table.filter(entry => entry.pgid === piGroup);
    const inTools = toolGroups.map(pgid => ({ pgid, rows: table.filter(entry => entry.pgid === pgid) }));
    const outside = [...alive(table).map(known => table.find(entry => entry.pid === known.pid)), ...table.filter(entry => entry.command.includes(root) && entry.pid !== process.pid && !tracked.some(known => known.pid === entry.pid))]
      .filter(entry => entry.pgid !== piGroup && !toolGroups.includes(entry.pgid));
    console.log(`\n── kill 后 ${moment} 秒（实际 ${((Date.now() - killedAt) / 1000).toFixed(1)} 秒）──`);
    console.log(`   pi 的组长 ${piGroup}：${leader ? '还在' : '不在了'}；pi 的组 ${piGroup} 下 ${inPi.length} 个进程：`);
    console.log(show(inPi));
    for (const { pgid, rows } of inTools) { console.log(`   账本 tool_groups 的组 ${pgid} 下 ${rows.length} 个进程：`); console.log(show(rows)); }
    if (!inTools.length) console.log('   账本 tool_groups 是空的');
    console.log(`   出了组（不在 pi 的组、也不在账上任何工具组）但还活着的 ${outside.length} 个：`);
    console.log(show(outside));
    result.moments[moment] = { pi_leader: !!leader, pi_group: inPi.length, tool_groups: inTools.map(({ pgid, rows }) => ({ pgid, count: rows.length })), outside: outside.map(entry => entry.pid) };
  }
  result.model = { asked: turnsAsked, answered: turnsAnswered, after_kill: modelLog.filter(entry => entry.portalGone).map(entry => ({ secs: +((entry.at - killedAt) / 1000).toFixed(1), turn: entry.turn, last: entry.last, text: entry.lastText })) };
  console.log(`\n模型在 kill 之后又被问了 ${result.model.after_kill.length} 次：${JSON.stringify(result.model.after_kill)}`);
  const midway = await row(taskId);
  console.log(`重起之前账本这一行：${JSON.stringify({ status: midway.status, tool_groups: midway.tool_groups, side_effects_may_remain: midway.side_effects_may_remain })}`);

  // ── The same Portal again, over the same state directory. ──
  console.log('\n══ 重起同一个临时门户 ══');
  const leftBefore = alive(processes());
  const restartedAt = Date.now();
  const second = await startPortal();
  opened.push(openInInstalled(second.pid));
  await until(async () => (await row(taskId))?.status !== 'running', 'the restarted Portal to reconcile the task', 60_000);
  await until(async () => (await row(taskId))?.callback_pending !== true || Date.now() - restartedAt > 20_000, 'the callback', 30_000);
  await sleep(1500);
  const after = await row(taskId);
  const table = processes();
  const leftAfter = alive(table).map(known => table.find(entry => entry.pid === known.pid));
  const about = callbacks.filter(({ body }) => body.task_id === taskId);
  console.log(`门户进程 ${second.pid}，对账用了 ${((Date.now() - restartedAt) / 1000).toFixed(1)} 秒（含等回调）`);
  console.log(`账本这一行：${JSON.stringify({ status: after.status, error: after.error, callback: after.callback, callback_pending: after.callback_pending, side_effects_may_remain: after.side_effects_may_remain })}`);
  console.log(`假 Heart 收到这件任务的回调 ${about.length} 条：${about.map(({ body }) => JSON.stringify({ status: body.result.status, error: body.result.error, side_effects_may_remain: body.result.side_effects_may_remain })).join('；')}`);
  console.log(`重起之前还活着的 ${leftBefore.length} 个：${leftBefore.map(entry => entry.pid).join('、') || '无'}`);
  console.log(`对账之后真实残留 ${leftAfter.length} 个：`);
  console.log(show(leftAfter));
  result.reconcile = { status: after.status, side_effects_may_remain: after.side_effects_may_remain, callback: about.length ? about[0].body.result.side_effects_may_remain : null, callbacks: about.length,
    alive_before: leftBefore.map(entry => entry.pid), alive_after: leftAfter.map(entry => ({ pid: entry.pid, pgid: entry.pgid, command: entry.command.slice(0, 60) })) };
  result.agrees = after.side_effects_may_remain === (leftAfter.length > 0);
  console.log(`对照：side_effects_may_remain=${after.side_effects_may_remain}，真实残留 ${leftAfter.length} 个 → ${result.agrees ? '一致' : after.side_effects_may_remain ? '多报（说可能还有，其实没有）' : '漏报（说干净，其实还有）'}`);
  console.log(`两次起的门户进程打开 ${installed} 下的文件数：${opened.join('、')}`);
  result.opened_installed = opened;
  finished = true;
} catch (error) {
  console.error(error);
  if (diagnostics) console.error(`Portal 的输出（末尾）：\n${diagnostics}`);
} finally {
  console.log('\n══ 收尾 ══');
  if (portal && portal.exitCode === null && portal.signalCode === null) {
    const self = processes().find(entry => entry.pid === portal.pid);
    if (self && self.command.includes(binary) && self.command.includes(root)) {
      const exited = once(portal, 'exit');
      portal.kill('SIGTERM');
      const stuck = setTimeout(() => portal.kill('SIGKILL'), 15_000);
      await exited;
      clearTimeout(stuck);
      console.log(`自己起的门户 ${portal.pid} 已退出（核对过 pid 和命令行）`);
    }
  }
  // Only what this script saw Portal start, still the same process, and what carries the temporary directory.
  const mine = () => { const table = processes(); return [...alive(table), ...(root ? table.filter(entry => entry.command.includes(root) && entry.pid !== process.pid && !tracked.some(known => known.pid === entry.pid)) : [])]; };
  const left = mine();
  for (const { pid } of left) try { process.kill(pid, 'SIGKILL'); } catch {}
  for (const socket of sockets) socket.destroy();
  for (const server of [heart, model]) { server?.closeAllConnections(); server?.close(); }
  await sleep(300);
  const still = mine();
  if (root) await rm(root, { recursive: true, force: true });
  console.log(`收掉自己起的进程 ${left.length} 个（${left.map(entry => entry.pid).join('、')}），还剩 ${still.length} 个；临时目录已删`);
  result.cleanup = { killed: left.length, left: still.length };
}
console.log(`RESULT ${JSON.stringify(result)}`);
process.exit(finished ? 0 : 1);
