// Run as a module in the SDK fixture by tests/fabric_iq.rs.
import assert from 'node:assert/strict';
import { RayfinClient, suppliedToken } from '@microsoft/rayfin-client';
import { connectorsService } from '@microsoft/rayfin-connectors';
import {
  createFabricIqMcpConnectorClient,
  fabricIqMcp,
} from '@microsoft/rayfin-connector-fabric-iq-mcp';

const { api, session, discoveryOnly } = JSON.parse(process.env.RL_SDK_TEST);
const client = RayfinClient.create({
  baseUrl: api,
  publishableKey: 'pk',
  auth: suppliedToken({ accessToken: async () => session }),
  services: {
    connectors: connectorsService({
      configs: { assistant: { connector: 'fabriciqmcp' } },
      runtime: { assistant: fabricIqMcp() },
    }),
  },
});
const assistant = createFabricIqMcpConnectorClient(client.connectors.assistant);
try {
  const { tools } = await assistant.listTools();
  assert.ok(tools.some((tool) => tool.name === 'AskPowerBI'));
  if (!discoveryOnly) {
    const id = '11111111-1111-1111-1111-111111111111';
    const question = (content) => ({ role: 'user', content });
    const statuses = [];
    const first = await assistant.ask(id, [question('Sales?')], {
      onTaskUpdate: ({ status }) => statuses.push(status),
    });
    assert.deepEqual(statuses, ['working', 'completed']);
    assert.equal(first.result.content[0].text, 'Sales: 42');
    const next = await assistant.ask(id, [...first.messages, question('By region?')]);
    assert.equal(next.result.content[0].text, 'West: 42');
    const controller = new AbortController();
    await assert.rejects(assistant.ask(id, [question('Cancel?')], {
      signal: controller.signal,
      onTaskUpdate: () => controller.abort(),
    }), { name: 'AbortError' });
  }
} finally {
  await assistant.close();
  client.dispose();
}
