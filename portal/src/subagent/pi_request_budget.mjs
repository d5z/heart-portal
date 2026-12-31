const MODEL_BODY_LIMIT = 2 * 1024 * 1024;
const MODEL_HISTORY_THRESHOLD = 1536 * 1024;
const MODEL_TOOL_TEXT_LIMIT = 32 * 1024;
const MODEL_IMAGE_LIMIT = 256 * 1024;
const MODEL_IMAGE_TOTAL = 512 * 1024;
const TOOL_IMAGE_LABEL = 'Attached image(s) from tool result:';

// Keep the model ID in Pi sessions and receipts. Only the wire format changes.
export function gatewayRequestBody(body, heartEnv) {
  if (!heartEnv) return body;
  const payload = JSON.parse(body);
  if (heartEnv === 'cn') payload.model = 'default';
  else if (heartEnv === 'pre' && payload.model === '') delete payload.model;
  else return body;
  return JSON.stringify(payload);
}

function jsonBytes(value) {
  return Buffer.byteLength(JSON.stringify(value));
}

function excerpt(text, limit, notice) {
  if (jsonBytes(text) <= limit) return text;
  let low = 0, high = Math.min(text.length, limit);
  while (low < high) {
    const count = Math.ceil((low + high) / 2);
    const head = Math.ceil(count * 2 / 3);
    const candidate = text.slice(0, head) + notice + text.slice(text.length - (count - head));
    if (jsonBytes(candidate.toWellFormed()) <= limit) low = count;
    else high = count - 1;
  }
  const head = Math.ceil(low * 2 / 3);
  return (text.slice(0, head) + notice + text.slice(text.length - (low - head))).toWellFormed();
}

function isPrompt(message) {
  return message.role === 'user' && message.content?.[0]?.text !== TOOL_IMAGE_LABEL;
}

function compactRequestHistory(payload) {
  const { messages } = payload;
  const first = messages.findIndex(message => !['system', 'developer'].includes(message.role));
  if (first < 0) return;
  const latestPrompt = messages.findLastIndex(isPrompt);
  const prompt = messages[latestPrompt];
  const fixed = messages.slice(0, first);
  const historyBytes = messages.map(message => jsonBytes(message) + 1);
  const excess = jsonBytes(payload) - MODEL_HISTORY_THRESHOLD + 64 * 1024;
  let removed = 0, cut = first;
  for (let index = first; index < messages.length; index++) {
    const message = messages[index];
    // Cut only before a real user turn or a complete assistant tool-call batch.
    // Its tool receipts and any image follow-up must stay with the original call.
    if (index > first && (isPrompt(message) || message.tool_calls?.length)) {
      cut = index;
      if (removed >= excess + (latestPrompt < index ? historyBytes[latestPrompt] || 0 : 0)) break;
    }
    removed += historyBytes[index];
  }
  if (cut === first) return;

  const notes = [];
  let noteBytes = 0;
  for (let index = cut - 1; index >= first && noteBytes < 20 * 1024; index--) {
    if (index === latestPrompt) continue;
    const { role, content, tool_calls: calls, tool_call_id: callId } = messages[index];
    const text = typeof content === 'string' ? content : content?.filter(part => part.type === 'text').map(part => part.text).join('\n') || '';
    const tools = calls?.map(call => `${call.function.name} ${excerpt(call.function.arguments, 512, ' … ')}`).join('\n');
    if (!text && !tools) continue;
    const line = `${role}${callId ? ` (${callId})` : ''}: ${excerpt(text + (tools ? '\n' + tools : ''), 2048, ' … ')}`;
    notes.push(line);
    noteBytes += jsonBytes(line) + 1;
  }
  const summary = { role: 'user', content: 'Earlier context excerpts for reference. Use the current request and retained tool receipts to continue. The original history remains in the session.\n' + notes.reverse().join('\n') };
  const recent = messages.slice(cut);
  const compacted = [...fixed, summary, ...(prompt && latestPrompt < cut ? [prompt] : []), ...recent];
  if (jsonBytes(compacted) < jsonBytes(messages)) payload.messages = compacted;
}

async function fitModelRequest(body, resizeImage, history) {
  if (Buffer.byteLength(body) <= MODEL_TOOL_TEXT_LIMIT) return body;
  const payload = JSON.parse(body);
  const calls = payload.messages.flatMap(message => message.tool_calls || []);
  const pagedReads = new Set(calls
    .filter(call => ['web_read', 'web_read_page', 'portal_computer'].includes(call.function.name)).map(call => call.id));
  // Pi groups images from parallel tools after all their text receipts. Match
  // the original screenshots so a neighboring file read keeps its own budget.
  const screenshots = new Set();
  for (const message of history) {
    if (message.role !== 'toolResult' || message.toolName !== 'portal_computer') continue;
    for (const part of message.content) if (part.type === 'image') screenshots.add(part.data);
  }
  let imageBytes = MODEL_IMAGE_TOTAL, changed = false;
  for (let i = payload.messages.length - 1; i >= 0; i--) {
    const message = payload.messages[i];
    // Keep JSON pages intact. Web reads carry a cursor, and Desktop bounds
    // computer snapshots below this budget, including escaping and multibyte text.
    const textLimit = pagedReads.has(message.tool_call_id) ? 128 * 1024 : MODEL_TOOL_TEXT_LIMIT;
    if (message.role === 'tool' && typeof message.content === 'string' && jsonBytes(message.content) > textLimit) {
      message.content = excerpt(message.content, textLimit,
        '\n[Tool output shortened for the model. The full result remains in the session. Use a narrower read or save command output to a file.]\n');
      changed = true;
    }
    if (!Array.isArray(message.content)) continue;
    for (let index = message.content.length - 1; index >= 0; index--) {
      const part = message.content[index];
      if (part.type !== 'image_url') continue;
      const url = part.image_url.url;
      const size = Buffer.byteLength(url);
      const detailed = message.role === 'user' && message.content[0]?.text === TOOL_IMAGE_LABEL
        && screenshots.has(url.slice(url.indexOf(',') + 1));
      const maxBytes = detailed
        ? (imageBytes === MODEL_IMAGE_TOTAL ? 1_200_064 : imageBytes)
        : Math.min(imageBytes, MODEL_IMAGE_LIMIT);
      if (size <= maxBytes) { imageBytes = Math.max(0, imageBytes - size); continue; }
      const match = /^data:(image\/[^;,]+);base64,/.exec(url);
      const image = match && maxBytes >= 32 * 1024 && await resizeImage({ mimeType: match[1], data: url.slice(match[0].length) }, { maxBytes: maxBytes - 64 });
      if (image) {
        const next = `data:${image.mimeType};base64,${image.data}`;
        imageBytes -= Buffer.byteLength(next);
        const note = `[Image resized for the model from ${image.originalWidth}×${image.originalHeight} to ${image.width}×${image.height}. The original remains in the session.]`;
        message.content.splice(index, 1, { ...part, image_url: { ...part.image_url, url: next } }, { type: 'text', text: note });
      } else message.content[index] = { type: 'text', text: '[Image omitted from this model request because of the image budget. The original remains in the session.]' };
      changed = true;
    }
  }
  if (jsonBytes(payload) > MODEL_HISTORY_THRESHOLD) {
    const previous = payload.messages;
    compactRequestHistory(payload);
    changed ||= previous !== payload.messages;
  }
  return changed ? JSON.stringify(payload) : body;
}
