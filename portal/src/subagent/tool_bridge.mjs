import net from 'node:net';
export const definitions = /*PORTAL_TOOL_DEFINITIONS*/[];
export default function portalTools(pi, imageTools, acceptsImages) {
  const names = definitions.map(tool => tool.name);
  const batch = /*PORTAL_FILE_BATCH*/null;
  function send(message, signal) {
    return new Promise((resolve, reject) => {
      let data = ''; let finished = false;
      const socket = net.createConnection({ host: '127.0.0.1', port: Number(process.env.PORTAL_TOOL_PORT) });
      const finish = (error, value) => {
        if (finished) return; finished = true;
        signal?.removeEventListener('abort', abort); socket.destroy();
        if (error) reject(error); else resolve(value);
      };
      const abort = () => finish(new Error('Tool call cancelled'));
      if (signal?.aborted) { abort(); return; }
      signal?.addEventListener('abort', abort, { once: true });
      // Portal owns execution and user approval deadlines after connection.
      socket.setTimeout(5000, () => finish(new Error('Portal tool connection timed out')));
      socket.once('connect', () => socket.setTimeout(0));
      socket.setEncoding('utf8');
      socket.on('connect', () => socket.write(JSON.stringify({token:process.env.PORTAL_TOOL_TOKEN, ...message})+'\n'));
      socket.on('data', chunk => {
        data += chunk;
        if (data.length > 16000000 * (message.fileCalls?.length ?? 1)) { finish(new Error('Portal result too large')); return; }
        if (data.includes('\n')) { try { finish(null, JSON.parse(data.split('\n')[0])); } catch (error) { finish(error); } }
      });
      socket.on('error', error => finish(error));
      socket.on('close', () => { if (!finished) finish(new Error('Portal tool broker closed')); });
    });
  }
  // Pi invokes the validated parallel calls for one turn together. Flush before
  // the next event-loop iteration, without collecting calls across tasks.
  const groups = new Map();
  function queueFile(call, signal) {
    return new Promise((resolve,reject) => {
      if (!groups.has(signal)) {
        const pending = [];
        groups.set(signal,pending);
        setImmediate(async () => {
          groups.delete(signal);
          const fileCalls = pending.map(item => item.call);
          if (pending.length === 1 || pending.length > batch.limit ||
              Buffer.byteLength(JSON.stringify({token:process.env.PORTAL_TOOL_TOKEN,fileCalls})) + 1 > batch.bytes) {
            for (const item of pending) send(item.call,signal).then(item.resolve,item.reject);
            return;
          }
          try {
            const results = await send({fileCalls},signal);
            if (!Array.isArray(results) || results.length !== pending.length)
              throw new Error('Invalid file batch result');
            pending.forEach((item,index) => item.resolve(results[index]));
          } catch (error) {
            for (const item of pending) item.reject(error);
          }
        });
      }
      groups.get(signal).push({call,resolve,reject});
    });
  }
  for (const tool of definitions) pi.registerTool({
    name: tool.name, label: tool.name, description: tool.description,
    promptSnippet: tool.promptSnippet, promptGuidelines: tool.promptGuidelines,
    parameters: tool.inputSchema,
    async execute(callId, args, signal) {
      const toolArgs = tool.name === 'portal_exec' && args.max_output_bytes === undefined
        ? { ...args, max_output_bytes: 16000 } : args;
      const call = { callId, tool:tool.name, arguments:toolArgs };
      const value = batch && batch.tools.includes(tool.name)
        ? await queueFile(call, signal) : await send(call, signal);
      if (value.isError) {
        const message = value.content?.filter(x => x.type === 'text').map(x => x.text).join('\n');
        throw new Error([
          message || 'Portal denied the operation',
          value.failure_code,
          value.next_action,
          (tool.name === 'web_read' || tool.name === 'web_search') && /\bbuiltin_search_user_quota\b/.test(message)
            ? 'Being Home 当前账号的本项网页额度已用尽。停止重试此操作；若使用已有搜索摘要，请注明依据，勿声称已读取正文。' : undefined,
        ].filter(Boolean).join('\n'));
      }
      if (tool.name === 'web_search') {
        for (const block of value.content) {
          if (block.type !== 'text' || block.text.length <= 1200) continue;
          let page;
          try { page = JSON.parse(block.text); } catch { continue; }
          if (!Array.isArray(page?.results)) continue;
          let shortened = false;
          for (const [index, hit] of page.results.entries()) {
            if (!Array.isArray(hit?.highlights) || !hit.highlights.every(text => typeof text === 'string')) continue;
            const text = hit.highlights.join('\n');
            // Keep the top hits substantive and retain links and dates for the remaining candidates.
            const excerptChars = index < 2 ? 1000 : 400;
            if (text.length <= excerptChars) continue;
            hit.highlights = [text.slice(0, excerptChars).replace(/[\uD800-\uDBFF]$/, '') + '…'];
            shortened = true;
          }
          if (shortened) page.excerpt_note = 'Long search highlights are shortened. Read the source URL to verify a claim in context.';
          if (shortened) block.text = JSON.stringify(page);
        }
      }
      if (!acceptsImages() && value.content.some(part => part.type === 'image')) {
        value.content = value.content.filter(part => part.type !== 'image');
        value.content.push({ type: 'text', text: 'The current model cannot see the returned image. Report this limitation when visual verification is required.' });
      } else if (imageTools && tool.name === 'portal_file_read') {
        const image = value.content.find(part => part.type === 'image');
        if (image) {
          const resized = await imageTools.resizeImage(image);
          if (resized?.wasResized) {
            image.data = resized.data;
            image.mimeType = resized.mimeType;
            value.content.push({ type: 'text', text: imageTools.formatDimensionNote(resized) });
          }
        }
      }
      if (tool.name === 'portal_search' && value.truncated) {
        value.content.push({ type: 'text', text: 'Search results truncated. Narrow the pattern or path to see more matches.' });
      }
      if ((tool.name === 'portal_file_write' || tool.name === 'portal_file_edit') && value.sha256) {
        value.content.push({ type: 'text', text: `Saved sha256: ${value.sha256}\nThis is the digest of the saved bytes. Use it for the next guarded edit or report it directly. If the requested checks are complete, deliver now.` });
      }
      const { duration_ms, total_output_bytes, truncated, exit_code } = value;
      const details = { duration_ms, total_output_bytes, truncated, exit_code };
      if ((tool.name === 'portal_file_write' || tool.name === 'portal_file_edit') && value.path) {
        details.saved_file = { path: value.path, bytes: value.bytes };
      }
      return { content: value.content, details };
    }
  });
  pi.on('session_start', () => pi.setActiveTools(names));
  let clippedReply = false;
  pi.on('message_end', ({ message }) => {
    if (message.role === 'assistant') clippedReply = message.stopReason === 'length';
  });
  pi.on('tool_call', event => {
    if (!names.includes(event.toolName)) return { block: true, reason: 'Only Portal broker tools are allowed' };
    if (clippedReply) return { block: true, reason: 'The model reached its output limit before finishing this response. This operation did not run. Use the evidence already gathered and submit a shorter complete operation.' };
  });
}
