import net from 'node:net';
export const definitions = /*PORTAL_TOOL_DEFINITIONS*/[];
// Self-hosted model gateways commonly cap a request body at 2 MiB. Keep one
// base64 image within half of that so the conversation text still fits.
const TOOL_IMAGE_MAX_BYTES = 1024 * 1024;
export default function portalTools(pi, imageTools, onToolFailure, resumeTools, autoResize = true) {
  const names = definitions.map(tool => tool.name);
  const registered = definitions.map(tool => ({
    name: tool.name, label: tool.name, description: tool.description,
    promptSnippet: tool.promptSnippet, promptGuidelines: tool.promptGuidelines,
    parameters: tool.inputSchema,
    async execute(_id, args, signal) {
      const value = await new Promise((resolve, reject) => {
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
        socket.setTimeout(430000, () => finish(new Error('Portal tool timed out')));
        socket.setEncoding('utf8');
        const toolArgs = tool.name === 'portal_exec' && args.max_output_bytes === undefined
          ? { ...args, max_output_bytes: 16000 } : args;
        socket.on('connect', () => socket.write(JSON.stringify({token:process.env.PORTAL_TOOL_TOKEN, tool:tool.name, arguments:toolArgs})+'\n'));
        socket.on('data', chunk => {
          data += chunk;
          if (data.length > 16000000) { finish(new Error('Portal result too large')); return; }
          if (data.includes('\n')) { try { finish(null, JSON.parse(data.split('\n')[0])); } catch (error) { finish(error); } }
        });
        socket.on('error', error => finish(error));
        socket.on('close', () => { if (!finished) finish(new Error('Portal tool broker closed')); });
      });
      if (value.isError) {
        const message = value.content?.filter(x => x.type === 'text').map(x => x.text).join('\n');
        onToolFailure?.(_id, value.failure_code);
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
      if (tool.name === 'portal_file_read') {
        const image = value.content.find(part => part.type === 'image');
        if (image && (autoResize || image.data.length > TOOL_IMAGE_MAX_BYTES)) {
          const resized = await imageTools?.resizeImage(image, { maxBytes: TOOL_IMAGE_MAX_BYTES });
          if (resized?.wasResized) {
            image.data = resized.data;
            image.mimeType = resized.mimeType;
            // A same-size re-encode keeps screenshot coordinates; only a smaller image needs the scale note.
            if (resized.width !== resized.originalWidth) value.content.push({ type: 'text', text: imageTools.formatDimensionNote(resized) });
          }
          if (image.data.length > TOOL_IMAGE_MAX_BYTES) throw new Error('图片超过 1 MiB，压缩失败。请改用较小的图片或截取目标区域。');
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
  }));
  for (const tool of registered) {
    pi.registerTool(tool);
    if (resumeTools && ['portal_screenshot', 'portal_file_read'].includes(tool.name)) resumeTools.set(tool.name, tool);
  }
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
