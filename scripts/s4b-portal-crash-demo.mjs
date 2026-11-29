// S4b: Portal dies under two running tasks and is started again. The Portal is a binary built from this checkout; the
// pi it runs is a shell script, and the Heart behind it is a local one that only keeps what it is sent.
//
//   node scripts/s4b-portal-crash-demo.mjs
//   HEART_PORTAL_BINARY=/path/to/heart-portal node scripts/s4b-portal-crash-demo.mjs
//
// The binary is target/release/heart-portal unless HEART_PORTAL_BINARY names another. One under ~/.heart-portal is
// refused, and so is one older than the sources: build it first (cargo build --release).
//
// Each task's pi starts a child in its own process group that writes a line a second and goes on when it is sent
// SIGTERM. For task A that child also starts a grandchild in a group of its own, which is how a process leaves the
// group; task B has none. Portal is then killed with SIGKILL, so nothing it would do on the way out happens, and
// started again over the same state directory.
//
// Portal gets an environment written out here, with HOME in the temporary directory, and is started the way the
// desktop starts it (client-managed, supervised, an explicit config), which is the launch that installs nothing. A
// client-managed Portal refuses to run a task without the interpreters its package ships, so it is pointed at a
// stand-in for them in the temporary directory: two empty files and their manifest. Nothing runs them; the pi is /bin/sh.
// Everything is on loopback and under one temporary directory. Every process this script starts has that directory in
// its command line; at the end only processes that have it there are killed, and the directory is removed.
//
// Every line is read from the process table, from files the processes wrote, from Portal's ledger, or from what the
// Heart received. ✓ or ✗ in front of each, DEMO_EXIT=<code> at the end: 0 when all are ✓, 1 otherwise. About 12 seconds.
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
const loomToken = 's4b-crash-demo';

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

let root, portal, heart, diagnostics = '';
const sockets = new Set();
try {
  if (!existsSync(binary)) throw new Error(`no Portal binary at ${binary}: run cargo build --release, or set HEART_PORTAL_BINARY`);
  if ((await realpath(binary)).startsWith(installed + path.sep)) throw new Error(`${binary} is the installed Portal; this script only runs a build of the checkout`);
  const sources = (await readdir(path.join(repo, 'portal', 'src'), { recursive: true, withFileTypes: true })).filter(entry => entry.isFile());
  const newest = Math.max(...await Promise.all(sources.map(async entry => (await stat(path.join(entry.parentPath, entry.name))).mtimeMs)));
  // Short: Portal puts a socket path under the state directory, and those have a length limit.
  root = await realpath(await mkdtemp('/tmp/s4b-demo-'));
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

  // ── The processes a task leaves behind. Each writes its PID, then a line a second, and every signal it can catch. ──
  // It lets go of pi's output first: that is a pipe to Portal, and with Portal dead the shell's own word about a
  // killed sleep would end it with SIGPIPE before it got to say which signal came.
  await writeFile(path.join(root, 'writer.sh'), `exec > /dev/null 2>&1
for signal in HUP INT QUIT TERM USR1 USR2; do trap "echo $signal >> '$1/$2.signals'" $signal; done
if [ "$3" = grandchild ]; then
  set -m
  /bin/sh "$1/writer.sh" "$1" "$3-of-$2" &
  set +m
fi
echo $$ > "$1/$2.pid"
while :; do date +%s >> "$1/$2.log"; sleep 1; done
`);
  // The pi: one that has no daemon mode, so Portal runs it once per task (--print --mode json). It never ends by itself.
  const pi = path.join(root, 'fake-pi');
  await writeFile(pi, `#!/bin/sh
case "$*" in
  *--daemon-socket*) echo 'Error: Unknown option: --daemon-socket' >&2; exit 1 ;;
esac
case "$*" in
  *'[task-a]'*) /bin/sh '${root}/writer.sh' '${root}' a-child grandchild & echo $$ > '${root}/a-pi.pid' ;;
  *) /bin/sh '${root}/writer.sh' '${root}' b-child & echo $$ > '${root}/b-pi.pid' ;;
esac
echo '{"type":"agent_start"}'
wait
`);
  await chmod(pi, 0o755);
  const pidOf = async name => Number(await readFile(path.join(root, `${name}.pid`), 'utf8').catch(() => ''));
  const lines = async name => (await readFile(path.join(root, `${name}.log`), 'utf8').catch(() => '')).split('\n').filter(Boolean).length;
  const signals = async name => (await readFile(path.join(root, `${name}.signals`), 'utf8').catch(() => '')).split('\n').filter(Boolean);
  /** How many lines the process wrote in the next two and a half seconds. */
  const grows = async name => { const before = await lines(name); await sleep(2500); return await lines(name) - before; };

  // ── The Heart: it takes callbacks and the relay handshake, and never calls a tool. ──
  const callbacks = [];
  heart = createServer(async (request, response) => {
    let raw = '';
    for await (const chunk of request) raw += chunk;
    const url = new URL(request.url, 'http://heart');
    if (request.method !== 'POST' || url.pathname !== `/${being}/api/callback`) { response.writeHead(404).end(); return; }
    callbacks.push({ token: url.searchParams.get('token'), body: JSON.parse(raw) });
    response.writeHead(202, { 'Content-Type': 'application/json' }).end('{}');
  });
  // The relay is a WebSocket. Only what Portal's handshake and keepalive need of one is here.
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
        else if (opcode === 1 && !greeted) { greeted = true; send(1, JSON.stringify({ ok: true, relay_keepalive: 'text-v1' })); }
        else if (opcode === 1 && JSON.parse(payload).type === 'keepalive') send(1, JSON.stringify({ type: 'keepalive_ack' }));
      }
    });
  });
  await new Promise(resolve => heart.listen(0, '127.0.0.1', resolve));
  const link = `http://127.0.0.1:${heart.address().port}/${being}/?token=${loomToken}`;

  // ── Portal, started the same way both times. ──
  const configFile = path.join(root, 'portal.toml');
  const quoted = JSON.stringify;
  await writeFile(configFile, `name = "s4b-crash-demo"
workspace = ${quoted(workspace)}
bind = "127.0.0.1:0"
kits_enabled = false

[tools]
custom_tools_enabled = false

[subagent]
enabled = true
auto_install = false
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
  const ledger = async () => JSON.parse(await readFile(path.join(state, 'ledger.json'), 'utf8')).tasks;
  const openInInstalled = pid => spawnSync('/usr/sbin/lsof', ['-p', String(pid), '-Fn'], { encoding: 'utf8' }).stdout.split('\n')
    .filter(line => line.startsWith('n' + installed)).length;

  const first = await startPortal();
  console.log(`门户进程 ${first.pid}，状态目录 ${state}`);
  const inInstalled = openInInstalled(first.pid);

  // ── 2. Two tasks, submitted the way the desktop submits one. ──
  console.log('\n══ 2. 提交任务 ══');
  const capability = await published('.portal-work.json');
  const submit = async brief => {
    const response = await fetch(`http://127.0.0.1:${capability.port}/api/subagent/tasks`, { method: 'POST',
      headers: { 'Content-Type': 'application/json', Authorization: `Bearer ${capability.token}` }, body: JSON.stringify({ brief, workdir: path.join(workspace, 'proj'), scene_id: 'desktop-main' }) });
    if (!response.ok) throw new Error(`Portal refused the task (HTTP ${response.status}): ${await response.text()}`);
    return (await response.json()).task_id;
  };
  const taskA = await submit('[task-a] 起一个同组子进程，子进程再起一个出组的孙进程');
  const taskB = await submit('[task-b] 只起一个同组子进程');
  await until(async () => await pidOf('a-pi') && await pidOf('a-child') && await pidOf('grandchild-of-a-child') && await pidOf('b-pi') && await pidOf('b-child'), 'the tasks to start their processes');
  const [aPi, aChild, grandchild, bPi, bChild] = await Promise.all(['a-pi', 'a-child', 'grandchild-of-a-child', 'b-pi', 'b-child'].map(pidOf));
  await until(async () => (await ledger()).filter(row => row.process_group).length === 2, 'both groups to be on record');
  const table = processes();
  const row = pid => table.find(entry => entry.pid === pid);
  console.log(`任务 A ${taskA}：pi ${aPi}（组 ${row(aPi)?.pgid}），子进程 ${aChild}（组 ${row(aChild)?.pgid}），孙进程 ${grandchild}（组 ${row(grandchild)?.pgid}）`);
  console.log(`任务 B ${taskB}：pi ${bPi}（组 ${row(bPi)?.pgid}），子进程 ${bChild}（组 ${row(bChild)?.pgid}）`);
  const recorded = Object.fromEntries((await ledger()).map(entry => [entry.task_id, entry]));
  for (const id of [taskA, taskB]) console.log(`账本 ${id}：${JSON.stringify({ status: recorded[id].status, exclusive_process: recorded[id].exclusive_process, process_group: recorded[id].process_group, process_started: recorded[id].process_started })}`);
  check('两个任务的 pi 各自成一组，子进程在 pi 的组里，孙进程在自己的组里', row(aPi)?.pgid === aPi && row(aChild)?.pgid === aPi && row(grandchild)?.pgid === grandchild && row(bPi)?.pgid === bPi && row(bChild)?.pgid === bPi && aPi !== bPi);
  check('账本两行都是 running，记着 pi 的进程组号和组长启动时间，exclusive_process 是 true', [[taskA, aPi], [taskB, bPi]].every(([id, group]) =>
    recorded[id].status === 'running' && recorded[id].process_group === group && typeof recorded[id].process_started === 'string' && recorded[id].exclusive_process === true));

  // ── 3. Portal is killed. ──
  console.log('\n══ 3. kill -9 门户 ══');
  const exited = once(first, 'exit');
  first.kill('SIGKILL');
  await exited;
  check(`门户进程 ${first.pid} 被 SIGKILL 杀掉了（退出信号 ${first.signalCode}）`, first.signalCode === 'SIGKILL' && !running(first.pid));
  const [aGrew, bGrew] = await Promise.all([grows('a-child'), grows('b-child')]);
  check(`门户死后，两个 pi 和两个子进程都还在；2.5 秒里子进程又各写了 ${aGrew}、${bGrew} 行`, [aPi, aChild, bPi, bChild].every(running) && aGrew >= 2 && bGrew >= 2);
  check('账本两行还是 running，假 Heart 还没收到任何回调', (await ledger()).every(entry => entry.status === 'running') && callbacks.length === 0);

  // ── 4. Portal starts again. ──
  console.log('\n══ 4. 重起门户 ══');
  const restartedAt = Date.now();
  const second = await startPortal();
  await until(() => callbacks.length >= 2, 'the Heart to be told about both tasks');
  console.log(`门户进程 ${second.pid}；重起后 ${((Date.now() - restartedAt) / 1000).toFixed(1)} 秒，假 Heart 收到 ${callbacks.length} 条回调`);
  for (const { body } of callbacks) console.log(`  ${body.task_id}：${JSON.stringify({ status: body.result.status, side_effects_may_remain: body.result.side_effects_may_remain, error: body.result.error })}`);
  check('两个 pi 和两个同组子进程都不在了', ![aPi, aChild, bPi, bChild].some(running));
  check('两个进程组里一个进程都不剩', !processes().some(entry => entry.pgid === aPi || entry.pgid === bPi));
  check(`两个子进程都先收到了 SIGTERM（它们接住了没退），之后才被 SIGKILL：${JSON.stringify(await signals('a-child'))}、${JSON.stringify(await signals('b-child'))}`,
    (await signals('a-child')).join() === 'TERM' && (await signals('b-child')).join() === 'TERM');
  const [aAfter, bAfter, grandchildGrew] = await Promise.all([grows('a-child'), grows('b-child'), grows('grandchild-of-a-child')]);
  check(`子进程写的文件不再长：2.5 秒里各多了 ${aAfter}、${bAfter} 行`, aAfter === 0 && bAfter === 0);
  check(`出组的孙进程 ${grandchild} 还活着，还在写（2.5 秒里 ${grandchildGrew} 行），没有收到任何信号`, running(grandchild) && grandchildGrew >= 2 && (await signals('grandchild-of-a-child')).length === 0);
  const about = id => callbacks.filter(({ body }) => body.task_id === id);
  check('任务 A（孙进程还活着）：假 Heart 收到 1 条 interrupted，side_effects_may_remain 是 true',
    about(taskA).length === 1 && about(taskA)[0].body.result.status === 'interrupted' && about(taskA)[0].body.result.side_effects_may_remain === true);
  check('任务 B（整组收干净）：假 Heart 收到 1 条 interrupted，side_effects_may_remain 是 false',
    about(taskB).length === 1 && about(taskB)[0].body.result.status === 'interrupted' && about(taskB)[0].body.result.side_effects_may_remain === false);
  check(`假 Heart 一共收到 ${callbacks.length} 条回调，每条都带对的 token`, callbacks.length === 2 && callbacks.every(({ token }) => token === loomToken));
  const after = Object.fromEntries((await ledger()).map(entry => [entry.task_id, entry]));
  for (const id of [taskA, taskB]) console.log(`账本 ${id}：${JSON.stringify({ status: after[id].status, callback: after[id].callback, side_effects_may_remain: after[id].side_effects_may_remain })}`);
  check('账本两行都是 interrupted、回调已发，side_effects_may_remain 分别是 true 和 false',
    after[taskA].status === 'interrupted' && after[taskA].side_effects_may_remain === true && after[taskB].status === 'interrupted' && after[taskB].side_effects_may_remain === false
    && after[taskA].callback === 'sent' && after[taskB].callback === 'sent');

  console.log(`\n门户的 HOME 是 ${home}`);
  check(`两次起的门户进程都没有打开 ${installed} 下的文件`, inInstalled === 0 && openInInstalled(second.pid) === 0);
  const touched = spawnSync('/usr/bin/find', [installed, '-newer', marker], { encoding: 'utf8' }).stdout.split('\n').filter(Boolean);
  console.log(`${installed} 里在这次运行期间被改过的文件：${touched.length} 个${touched.length ? '——' + touched.join('、') + '（正在用的门户自己也会写；这个脚本起的进程没有打开过那里的文件，见上一条）' : ''}`);
} catch (error) {
  console.error(error);
  if (diagnostics) console.error(`Portal 的输出（末尾）：\n${diagnostics}`);
  check('脚本跑到了最后', false);
} finally {
  // ── 5. Only what this script started: Portal, and the processes that have the temporary directory in their command line. ──
  console.log('\n══ 5. 收尾 ══');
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
  heart?.closeAllConnections();
  heart?.close();
  await sleep(300);
  const still = mine();
  if (root) await rm(root, { recursive: true, force: true });
  check(`自己起的门户已经退出；命令行里带 ${root} 的进程收掉了 ${left.length} 个（${left.map(row => row.pid).join('、')}），还剩 ${still.length} 个；临时目录已经删掉`,
    !!portal && !running(portal.pid) && still.length === 0 && !!root && !existsSync(root));
}
console.log(`DEMO_EXIT=${failed ? 1 : 0}`);
process.exit(failed ? 1 : 0);
