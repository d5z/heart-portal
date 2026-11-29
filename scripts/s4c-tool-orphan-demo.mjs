// S4c: what a task's executor started through the tool bridge is stopped with the task when Portal dies under it, and
// what Heart started itself is left alone. Then: a task that Portal's shutdown stopped is told to the being by the
// next Portal to start. The Portal is a binary built from this checkout; the pi it runs is a shell script, and the
// Heart behind it is a local one that keeps what it is sent and makes one tool call.
//
//   node scripts/s4c-tool-orphan-demo.mjs
//   HEART_PORTAL_BINARY=/path/to/heart-portal node scripts/s4c-tool-orphan-demo.mjs
//
// The binary is target/release/heart-portal unless HEART_PORTAL_BINARY names another. One under ~/.heart-portal is
// refused, and so is one older than the sources: build it first (cargo build --release).
//
// The pi has no tools of its own (`inherit_model`, the desktop's default), so it asks Portal's tool bridge: one
// portal_exec in the background, a process that writes a line a second and goes on when it is sent SIGTERM. The Heart
// asks for the very same command with portal_exec over the relay, with no task: the service a being leaves running.
// Portal is then killed with SIGKILL and started again over the same state directory. After that a second task is
// started the same way and Portal is ended with SIGTERM, started again, ended and started once more. Last, a third
// task, SIGKILL again, and this time a desktop that answers Portal that the being was already told.
//
// Portal gets an environment written out here, with HOME in the temporary directory, and is started the way the
// desktop starts it (client-managed, supervised, an explicit config), which is the launch that installs nothing. A
// client-managed Portal refuses to run a task without the interpreters its package ships, so it is pointed at a
// stand-in for them in the temporary directory: two empty files and their manifest. Nothing runs them; the pi is
// /bin/bash. Until the last step there is no desktop behind the file Portal would ask one through, as when the desktop
// is closed; in the last step a local server stands in for it and keeps what Portal asked.
// Everything is on loopback and under one temporary directory. Every process this script starts has that directory in
// its command line; at the end only processes that have it there are killed, and the directory is removed.
//
// Every line is read from the process table, from files the processes wrote, from Portal's ledger, or from what the
// Heart received. ✓ or ✗ in front of each, DEMO_EXIT=<code> at the end: 0 when all are ✓, 1 otherwise. About a minute.
import { spawn, spawnSync } from 'node:child_process';
import { createHash, randomUUID } from 'node:crypto';
import { once } from 'node:events';
import { existsSync } from 'node:fs';
import { chmod, mkdir, mkdtemp, readFile, readdir, realpath, rm, stat, writeFile } from 'node:fs/promises';
import { createServer } from 'node:http';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const repo = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const binary = path.resolve(process.env.HEART_PORTAL_BINARY || path.join(repo, 'target', 'release', 'heart-portal'));
// The installation in use, by the account's own home and not by $HOME.
const installed = path.join(os.userInfo().homedir, '.heart-portal');
const being = 'fixture';
const loomToken = 's4c-tool-orphan-demo';

let failed = false;
const check = (text, ok) => { failed ||= !ok; console.log(`${ok ? '✓' : '✗'} ${text}`); };
const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));
const until = async (met, what, ms = 20_000, every = 50) => {
  for (const end = Date.now() + ms; !(await met());) {
    if (Date.now() > end) throw new Error(`still waiting for ${what}`);
    await sleep(every);
  }
};
/** The process table: every process that has not exited. */
const processes = () => spawnSync('/bin/ps', ['-axo', 'pid=,ppid=,pgid=,stat=,command='], { encoding: 'utf8' }).stdout.split('\n')
  .map(row => /^\s*(\d+)\s+(\d+)\s+(\d+)\s+(\S+)\s+(.*)$/.exec(row)).filter(row => row && !row[4].startsWith('Z'))
  .map(([, pid, ppid, pgid, , command]) => ({ pid: Number(pid), ppid: Number(ppid), pgid: Number(pgid), command }));
const running = pid => processes().some(row => row.pid === pid);
const inGroup = pgid => processes().filter(row => row.pgid === pgid).length;

let root, portal, heart, desktop, diagnostics = '';
const sockets = new Set();
try {
  if (!existsSync(binary)) throw new Error(`no Portal binary at ${binary}: run cargo build --release, or set HEART_PORTAL_BINARY`);
  if ((await realpath(binary)).startsWith(installed + path.sep)) throw new Error(`${binary} is the installed Portal; this script only runs a build of the checkout`);
  const sources = (await readdir(path.join(repo, 'portal', 'src'), { recursive: true, withFileTypes: true })).filter(entry => entry.isFile());
  const newest = Math.max(...await Promise.all(sources.map(async entry => (await stat(path.join(entry.parentPath, entry.name))).mtimeMs)));
  // Short: Portal puts a socket path under the state directory, and those have a length limit.
  root = await realpath(await mkdtemp('/tmp/s4c-demo-'));
  const [home, profile, state, workspace, runtime] = ['home', 'profile', 'state', 'workspace', 'runtime'].map(name => path.join(root, name));
  for (const directory of [home, profile, workspace, path.join(workspace, 'proj'), path.join(runtime, 'bin')]) await mkdir(directory, { recursive: true });
  for (const name of ['python3', 'node']) await writeFile(path.join(runtime, 'bin', name), '');
  await writeFile(path.join(runtime, 'runtime.json'), JSON.stringify({ schema: 1, platform: process.platform, arch: process.arch,
    python: { version: '0', path: 'bin/python3' }, node: { version: '0', path: 'bin/node' } }));
  const marker = path.join(root, 'started');
  await writeFile(marker, '');

  console.log('══ 1. 准备 ══');
  console.log(`二进制：${binary}`);
  check('门户二进制是这个仓新编的：比 portal/src 里最新的源文件新', (await stat(binary)).mtimeMs > newest);

  // ── What gets started: it writes its PID, then a line a second, and every signal it can catch. ──
  // It lets go of its output first: that is a pipe to Portal, and with Portal dead the shell's own word about a
  // killed sleep would end it with SIGPIPE before it got to say which signal came.
  const writer = path.join(root, 'writer.sh');
  await writeFile(writer, `exec > /dev/null 2>&1
for signal in HUP INT QUIT TERM USR1 USR2; do trap "echo $signal >> '$1/$2.signals'" $signal; done
echo $$ > "$1/$2.pid"
while :; do date +%s >> "$1/$2.log"; sleep 1; done
`);
  /** The command that starts it. The task's executor and the Heart both ask Portal for exactly this, by another name. */
  const writes = name => `/bin/sh ${writer} ${root} ${name}`;
  // The pi: one that has no daemon mode, so Portal runs it once per task (--print --mode json), and no tools of its
  // own. It asks the tool bridge Portal gave it for one background process, named after the task, and never ends by itself.
  const pi = path.join(root, 'fake-pi');
  await writeFile(pi, `#!/bin/bash
case "$*" in
  *--daemon-socket*) echo 'Error: Unknown option: --daemon-socket' >&2; exit 1 ;;
esac
case "$*" in
  *'[task-1]'*) name=tool-1 ;;
  *'[task-2]'*) name=tool-2 ;;
  *) name=tool-3 ;;
esac
echo '{"type":"agent_start"}'
exec 3<>/dev/tcp/127.0.0.1/$PORTAL_TOOL_PORT
printf '{"token":"%s","tool":"portal_exec","arguments":{"command":"/bin/sh ${writer} ${root} %s","background":true}}\\n' "$PORTAL_TOOL_TOKEN" "$name" >&3
read -r reply <&3
exec 3<&-
echo "$reply" > '${root}/'$name.reply
echo $$ > '${root}/pi-of-'$name.pid
exec > /dev/null 2>&1
while :; do sleep 1; done
`);
  await chmod(pi, 0o755);
  const pidOf = async name => Number(await readFile(path.join(root, `${name}.pid`), 'utf8').catch(() => ''));
  const lines = async name => (await readFile(path.join(root, `${name}.log`), 'utf8').catch(() => '')).split('\n').filter(Boolean).length;
  const signals = async name => (await readFile(path.join(root, `${name}.signals`), 'utf8').catch(() => '')).split('\n').filter(Boolean);
  /** How many lines the process wrote in the next two and a half seconds. */
  const grows = async name => { const before = await lines(name); await sleep(2500); return await lines(name) - before; };

  // ── The Heart: it takes callbacks and the relay handshake, and makes the one tool call a being would. ──
  const callbacks = [];
  heart = createServer(async (request, response) => {
    let raw = '';
    for await (const chunk of request) raw += chunk;
    const url = new URL(request.url, 'http://heart');
    if (request.method !== 'POST' || url.pathname !== `/${being}/api/callback`) { response.writeHead(404).end(); return; }
    callbacks.push({ token: url.searchParams.get('token'), body: JSON.parse(raw) });
    response.writeHead(202, { 'Content-Type': 'application/json' }).end('{}');
  });
  // The relay is a WebSocket. Only what Portal's handshake, its keepalive and one tool call need of one is here.
  let relay, calls = 0;
  const waiting = new Map();
  heart.on('upgrade', (request, socket) => {
    const accept = createHash('sha1').update(request.headers['sec-websocket-key'] + '258EAFA5-E914-47DA-95CA-C5AB0DC85B11').digest('base64');
    socket.write(`HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: ${accept}\r\n\r\n`);
    sockets.add(socket);
    socket.on('close', () => sockets.delete(socket));
    // A Portal that was killed only stops sending. The socket is closed here.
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
        else if (!greeted) { greeted = true; relay = send; send(1, JSON.stringify({ ok: true, relay_keepalive: 'text-v1' })); }
        else {
          const message = JSON.parse(payload);
          if (message.type === 'keepalive') send(1, JSON.stringify({ type: 'keepalive_ack' }));
          else { waiting.get(message.id)?.(message); waiting.delete(message.id); }
        }
      }
    });
  });
  await new Promise(resolve => heart.listen(0, '127.0.0.1', resolve));
  const link = `http://127.0.0.1:${heart.address().port}/${being}/?token=${loomToken}`;
  /** One tool call over the relay, the way a being's arrives: no task with it. */
  const heartCalls = (name, args) => new Promise((resolve, reject) => {
    const id = ++calls;
    const timer = setTimeout(() => { waiting.delete(id); reject(new Error(`Portal did not answer ${name} within 20 seconds`)); }, 20_000);
    waiting.set(id, message => { clearTimeout(timer); resolve(message); });
    relay(1, JSON.stringify({ jsonrpc: '2.0', id, method: 'tools/call', params: { name, arguments: args } }));
  });

  // ── Portal, started the same way every time. ──
  const configFile = path.join(root, 'portal.toml');
  const quoted = JSON.stringify;
  await writeFile(configFile, `name = "s4c-tool-orphan-demo"
workspace = ${quoted(workspace)}
bind = "127.0.0.1:0"
kits_enabled = false

[tools]
custom_tools_enabled = false

[subagent]
enabled = true
auto_install = false
inherit_model = true
state_dir = ${quoted(state)}
command = [${quoted(pi)}]

[subagent.model]
provider = "openrouter"
model = "demo/model"
api_key = "sk-or-v1-demo"
`);
  const published = name => readFile(path.join(profile, name), 'utf8').then(JSON.parse).catch(() => null);
  const startPortal = async () => {
    const nonce = randomUUID();
    // Nothing is inherited: a shell a live Portal started carries that Portal's own launch identity.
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
  /** Ends Portal the way the desktop does when it quits, and answers how long Portal took to go. */
  const stopPortal = async child => {
    const began = Date.now(), exited = once(child, 'exit');
    child.kill('SIGTERM');
    await exited;
    await until(() => sockets.size === 0, 'the relay connection to close');
    return (Date.now() - began) / 1000;
  };
  const ledger = async () => JSON.parse(await readFile(path.join(state, 'ledger.json'), 'utf8')).tasks;
  const row = async id => (await ledger()).find(entry => entry.task_id === id);
  const openInInstalled = pid => spawnSync('/usr/sbin/lsof', ['-p', String(pid), '-Fn'], { encoding: 'utf8' }).stdout.split('\n')
    .filter(line => line.startsWith('n' + installed)).length;
  const submit = async brief => {
    const capability = await published('.portal-work.json');
    const response = await fetch(`http://127.0.0.1:${capability.port}/api/subagent/tasks`, { method: 'POST',
      headers: { 'Content-Type': 'application/json', Authorization: `Bearer ${capability.token}` }, body: JSON.stringify({ brief, workdir: path.join(workspace, 'proj'), scene_id: 'desktop-main' }) });
    if (!response.ok) throw new Error(`Portal refused the task (HTTP ${response.status}): ${await response.text()}`);
    return (await response.json()).task_id;
  };
  const about = id => callbacks.filter(({ body }) => body.task_id === id);
  const said = ({ body }) => JSON.stringify({ status: body.result.status, side_effects_may_remain: body.result.side_effects_may_remain, error: body.result.error });

  const first = await startPortal();
  console.log(`门户进程 ${first.pid}，状态目录 ${state}`);
  const opened = [openInInstalled(first.pid)];

  // ── 2. A task whose executor starts a process through the tool bridge, and the Heart starting one itself. ──
  console.log('\n══ 2. 任务的执行者经 tool bridge 起一个进程；Heart 自己直接起一个 ══');
  const task1 = await submit('[task-1] 经 tool bridge 调一次后台 portal_exec');
  await until(async () => await pidOf('tool-1') && await pidOf('pi-of-tool-1') && (await row(task1))?.tool_groups?.length === 1, 'the task to start its tool');
  const answer = await heartCalls('portal_exec', { command: writes('bystander'), background: true });
  const session = JSON.parse(answer.result?.content?.[0]?.text ?? '{}');
  await until(() => pidOf('bystander'), 'the Heart\'s own process to start');
  const [pi1, tool1, bystander] = await Promise.all(['pi-of-tool-1', 'tool-1', 'bystander'].map(pidOf));
  const table = processes();
  const group = pid => table.find(entry => entry.pid === pid)?.pgid;
  console.log(`任务 ${task1}：pi ${pi1}（组 ${group(pi1)}），它经 tool bridge 起的进程 ${tool1}（组 ${group(tool1)}）`);
  console.log(`Heart 直接调 portal_exec（没有任务号）起的进程 ${bystander}（组 ${group(bystander)}），门户回的会话 ${session.session_id}`);
  console.log(`两条命令只差一个名字：${writes('tool-1')} ／ ${writes('bystander')}`);
  const before = await row(task1);
  console.log(`账本 ${task1}：${JSON.stringify({ status: before.status, process_group: before.process_group, tools_outside_group: before.tools_outside_group, tool_groups: before.tool_groups })}`);
  check('三个进程各自成一组，父进程都是门户', [pi1, tool1, bystander].every(pid => group(pid) === pid && table.find(entry => entry.pid === pid)?.ppid === first.pid) && new Set([pi1, tool1, bystander]).size === 3);
  check('账本这一行是 running，记着 pi 的组，tool_groups 里正好一项：执行者起的那一组和它组长的启动时间',
    before.status === 'running' && before.process_group === pi1 && before.tool_groups.length === 1 && before.tool_groups[0].pgid === tool1 && typeof before.tool_groups[0].started === 'string' && before.tool_groups[0].started !== '');
  check(`Heart 自己起的那一组（${bystander}）不在账本任何一行里`, (await ledger()).every(entry => entry.process_group !== bystander && !(entry.tool_groups || []).some(tool => tool.pgid === bystander)));

  // ── 3. Portal is killed. ──
  console.log('\n══ 3. kill -9 门户 ══');
  const exited = once(first, 'exit');
  first.kill('SIGKILL');
  await exited;
  check(`门户进程 ${first.pid} 被 SIGKILL 杀掉了（退出信号 ${first.signalCode}）`, first.signalCode === 'SIGKILL' && !running(first.pid));
  const [toolGrew, bystanderGrew] = await Promise.all([grows('tool-1'), grows('bystander')]);
  check(`门户死后，pi、任务的工具进程、Heart 的进程都还在；2.5 秒里两个进程又各写了 ${toolGrew}、${bystanderGrew} 行`, [pi1, tool1, bystander].every(running) && toolGrew >= 2 && bystanderGrew >= 2);
  check('账本这一行还是 running，tool_groups 还是那一项；假 Heart 还没收到任何回调', (await row(task1)).status === 'running' && (await row(task1)).tool_groups.length === 1 && callbacks.length === 0);

  // ── 4. Portal starts again. ──
  console.log('\n══ 4. 重起门户 ══');
  const restartedAt = Date.now();
  const second = await startPortal();
  opened.push(openInInstalled(second.pid));
  await until(() => callbacks.length >= 1, 'the Heart to be told about the task');
  console.log(`门户进程 ${second.pid}；重起后 ${((Date.now() - restartedAt) / 1000).toFixed(1)} 秒，假 Heart 收到 ${callbacks.length} 条回调`);
  for (const callback of callbacks) console.log(`  ${callback.body.task_id}：${said(callback)}`);
  check('任务的 pi 和它的工具进程都不在了，两个组里一个进程都不剩', !running(pi1) && !running(tool1) && inGroup(pi1) === 0 && inGroup(tool1) === 0);
  check(`工具进程先收到了 SIGTERM（它接住了没退），之后才被 SIGKILL：${JSON.stringify(await signals('tool-1'))}`, (await signals('tool-1')).join() === 'TERM');
  const [toolAfter, bystanderAfter] = await Promise.all([grows('tool-1'), grows('bystander')]);
  check(`工具进程写的文件不再长：2.5 秒里多了 ${toolAfter} 行`, toolAfter === 0);
  check(`Heart 自己起的进程 ${bystander} 还活着，还在写（2.5 秒里 ${bystanderAfter} 行），没有收到任何信号：${JSON.stringify(await signals('bystander'))}`,
    running(bystander) && bystanderAfter >= 2 && (await signals('bystander')).length === 0);
  check('假 Heart 收到 1 条 interrupted，side_effects_may_remain 是 false（pi 的组和工具的组都确认收干净了）',
    callbacks.length === 1 && about(task1).length === 1 && about(task1)[0].body.result.status === 'interrupted' && about(task1)[0].body.result.side_effects_may_remain === false && about(task1)[0].token === loomToken);
  const after = await row(task1);
  console.log(`账本 ${task1}：${JSON.stringify({ status: after.status, callback: after.callback, callback_pending: after.callback_pending, side_effects_may_remain: after.side_effects_may_remain })}`);
  check('账本这一行是 interrupted、回调已发、不再待发，side_effects_may_remain 是 false',
    after.status === 'interrupted' && after.callback === 'sent' && after.callback_pending === null && after.side_effects_may_remain === false);

  // ── 5. A second task, and Portal is shut down under it. ──
  console.log('\n══ 5. 关机路径：SIGTERM 门户 ══');
  const task2 = await submit('[task-2] 经 tool bridge 调一次后台 portal_exec');
  await until(async () => await pidOf('tool-2') && await pidOf('pi-of-tool-2') && (await row(task2))?.tool_groups?.length === 1, 'the second task to start its tool');
  const [pi2, tool2] = await Promise.all(['pi-of-tool-2', 'tool-2'].map(pidOf));
  console.log(`任务 ${task2}：pi ${pi2}，它经 tool bridge 起的进程 ${tool2}`);
  const took = await stopPortal(second);
  console.log(`门户进程 ${second.pid} 收到 SIGTERM 后 ${took.toFixed(1)} 秒退出（退出码 ${second.exitCode}，信号 ${second.signalCode}）`);
  const stopped = await row(task2);
  console.log(`账本 ${task2}：${JSON.stringify({ status: stopped.status, error: stopped.error, callback: stopped.callback, callback_pending: stopped.callback_pending, side_effects_may_remain: stopped.side_effects_may_remain })}`);
  check('门户退出时，任务的 pi 和它的工具进程都已经不在了；工具进程也是先 SIGTERM 后 SIGKILL', !running(pi2) && !running(tool2) && inGroup(pi2) === 0 && inGroup(tool2) === 0 && (await signals('tool-2')).join() === 'TERM');
  check('账本这一行是 interrupted（不是 cancelled），原因写着「门户关机」，callback_pending 是 true',
    stopped.status === 'interrupted' && stopped.error.includes('门户关机') && stopped.callback_pending === true && stopped.side_effects_may_remain === false);
  await sleep(1000);
  check(`关机时没有回调：假 Heart 还是只有第 4 步那 1 条（现在 ${callbacks.length} 条）`, callbacks.length === 1);
  check(`Heart 自己起的进程 ${bystander} 还活着，没有收到任何信号`, running(bystander) && (await signals('bystander')).length === 0);

  // ── 6. The next Portal tells the being, once. ──
  console.log('\n══ 6. 再起门户：补发一次 ══');
  const third = await startPortal();
  opened.push(openInInstalled(third.pid));
  await until(() => callbacks.length >= 2, 'the Heart to be told about the second task');
  await sleep(1000);
  for (const callback of about(task2)) console.log(`  ${callback.body.task_id}：${said(callback)}`);
  check('假 Heart 收到 1 条补发：任务 2 的 interrupted，原因是门户关机，side_effects_may_remain 是 false',
    callbacks.length === 2 && about(task2).length === 1 && about(task2)[0].body.result.status === 'interrupted' && about(task2)[0].body.result.error.includes('门户关机') && about(task2)[0].body.result.side_effects_may_remain === false);
  const told = await row(task2);
  check(`账本这一行不再待发：${JSON.stringify({ callback: told.callback, callback_pending: told.callback_pending })}`, told.callback === 'sent' && told.callback_pending === null);
  await stopPortal(third);
  const fourth = await startPortal();
  opened.push(openInInstalled(fourth.pid));
  await sleep(2000);
  check(`再关再起一次（门户进程 ${fourth.pid}），没有再发：假 Heart 一共 ${callbacks.length} 条，任务 1、任务 2 各 1 条`, callbacks.length === 2 && about(task1).length === 1 && about(task2).length === 1);

  // ── 7. The desktop already told the being this run is lost. Portal asks it first, and then says nothing. ──
  console.log('\n══ 7. 桌面端已经告诉过 Being：门户先问一声，不再回调 ══');
  const questions = [];
  const desktopToken = randomUUID();
  desktop = createServer(async (request, response) => {
    let raw = '';
    for await (const chunk of request) raw += chunk;
    questions.push({ url: request.url, authorization: request.headers.authorization, body: JSON.parse(raw) });
    response.writeHead(200, { 'Content-Type': 'application/json' }).end(JSON.stringify({ text: 'told' }));
  });
  await new Promise(resolve => desktop.listen(0, '127.0.0.1', resolve));
  await writeFile(path.join(profile, '.portal-client.json'), JSON.stringify({ port: desktop.address().port, token: desktopToken }));
  const task3 = await submit('[task-3] 经 tool bridge 调一次后台 portal_exec');
  await until(async () => await pidOf('tool-3') && await pidOf('pi-of-tool-3') && (await row(task3))?.tool_groups?.length === 1, 'the third task to start its tool');
  const [pi3, tool3] = await Promise.all(['pi-of-tool-3', 'tool-3'].map(pidOf));
  const killed = once(fourth, 'exit');
  fourth.kill('SIGKILL');
  await killed;
  const fifth = await startPortal();
  opened.push(openInInstalled(fifth.pid));
  await until(async () => (await row(task3)).callback === 'suppressed', 'Portal to hear from the desktop');
  await sleep(1500);
  console.log(`任务 ${task3}：pi ${pi3}，工具进程 ${tool3}；kill -9 门户 ${fourth.pid}，重起为 ${fifth.pid}`);
  console.log(`门户问桌面端：${JSON.stringify(questions.map(question => question.body))}`);
  check('门户重起后问了桌面端一次：interrupted、这个任务号、任务的场景，带着桌面端发的令牌',
    questions.length === 1 && questions[0].url === '/command' && questions[0].authorization === `Bearer ${desktopToken}` && questions[0].body.verb === 'interrupted' && questions[0].body.args === task3
      && questions[0].body.sceneId === 'desktop-main' && questions[0].body.endpoint === link.split('/?')[0]);
  check('任务的 pi 和它的工具进程照样收掉了', !running(pi3) && !running(tool3) && inGroup(pi3) === 0 && inGroup(tool3) === 0 && (await signals('tool-3')).join() === 'TERM');
  const hushed = await row(task3);
  check(`桌面端答「told」，门户没有回调：假 Heart 还是 ${callbacks.length} 条，这个任务 ${about(task3).length} 条；账本 ${JSON.stringify({ status: hushed.status, callback: hushed.callback, callback_pending: hushed.callback_pending, side_effects_may_remain: hushed.side_effects_may_remain })}`,
    callbacks.length === 2 && about(task3).length === 0 && hushed.status === 'interrupted' && hushed.callback === 'suppressed' && hushed.callback_pending === null && hushed.side_effects_may_remain === false);

  const bystanderLast = await grows('bystander');
  check(`从头到尾，Heart 自己起的进程 ${bystander} 一直在写（最后 2.5 秒里 ${bystanderLast} 行，共 ${await lines('bystander')} 行），一个信号都没收到`,
    running(bystander) && bystanderLast >= 2 && (await signals('bystander')).length === 0);

  console.log(`\n门户的 HOME 是 ${home}`);
  check(`五次起的门户进程都没有打开 ${installed} 下的文件`, opened.every(count => count === 0));
  const touched = spawnSync('/usr/bin/find', [installed, '-newer', marker], { encoding: 'utf8' }).stdout.split('\n').filter(Boolean);
  console.log(`${installed} 里在这次运行期间被改过的文件：${touched.length} 个${touched.length ? '——' + touched.join('、') + '（正在用的门户自己也会写；这个脚本起的进程没有打开过那里的文件，见上一条）' : ''}`);
} catch (error) {
  console.error(error);
  if (diagnostics) console.error(`Portal 的输出（末尾）：\n${diagnostics}`);
  check('脚本跑到了最后', false);
} finally {
  // ── 8. Only what this script started: Portal, and the processes that have the temporary directory in their command line. ──
  console.log('\n══ 8. 收尾 ══');
  if (portal && portal.exitCode === null && portal.signalCode === null) {
    const exited = once(portal, 'exit');
    portal.kill();
    const stuck = setTimeout(() => portal.kill('SIGKILL'), 15_000);
    await exited;
    clearTimeout(stuck);
  }
  const mine = () => root ? processes().filter(row => row.command.includes(root) && row.pid !== process.pid) : [];
  const left = mine();
  for (const { pid } of left) try { process.kill(pid, 'SIGKILL'); } catch {}
  for (const socket of sockets) socket.destroy();
  for (const server of [heart, desktop]) {
    server?.closeAllConnections();
    server?.close();
  }
  await sleep(300);
  const still = mine();
  if (root) await rm(root, { recursive: true, force: true });
  check(`自己起的门户已经退出；命令行里带 ${root} 的进程收掉了 ${left.length} 个（${left.map(row => row.pid).join('、')}），还剩 ${still.length} 个；临时目录已经删掉`,
    !!portal && !running(portal.pid) && still.length === 0 && !!root && !existsSync(root));
}
console.log(`DEMO_EXIT=${failed ? 1 : 0}`);
process.exit(failed ? 1 : 0);
