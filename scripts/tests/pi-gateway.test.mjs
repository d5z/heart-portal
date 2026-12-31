import assert from 'node:assert/strict';
import test from 'node:test';
import { gatewayRequestBody } from '../../portal/src/subagent/pi_request_budget.mjs';

test('managed gateways use their own model selectors without rewriting other fields', () => {
  const request = { messages: [{ role: 'user', content: 'fixture' }], stream: true };
  for (const model of ['', 'glm5.3flash']) {
    const body = JSON.stringify({ ...request, model });
    assert.deepEqual(JSON.parse(gatewayRequestBody(body, 'cn')), { ...request, model: 'default' });
    assert.deepEqual(JSON.parse(gatewayRequestBody(body, 'pre')), model ? { ...request, model } : request);
    assert.equal(gatewayRequestBody(body, undefined), body);
    assert.equal(gatewayRequestBody(body, false), body);
  }
});
