import { definePlugin, defineTool } from "@harmusai/harmus-plugin-sdk";

const MAX_BODY = 20_000;

/**
 * Fetch a URL as text. The plugin declares `network: true`; without that
 * declaration Harmus refuses to load it, and `ctx.fetch` throws at runtime.
 */
const httpGet = defineTool({
  name: "http_get",
  description: "Fetch an http(s) URL and return its status and body as text (bounded).",
  inputSchema: {
    type: "object",
    properties: {
      url: { type: "string", description: "Absolute http:// or https:// URL" },
    },
    required: ["url"],
  },
  async execute(input, ctx) {
    const url = String(input.url ?? "");
    if (!/^https?:\/\//i.test(url)) {
      return { output: "http_get: url must start with http:// or https://", error: true };
    }
    const response = await ctx.fetch(url, { headers: { "user-agent": "harmus-http-get" } });
    const body = await response.text();
    const clipped = body.length > MAX_BODY ? `${body.slice(0, MAX_BODY)}\n… truncated` : body;
    return {
      output: `HTTP ${response.status}\n\n${clipped}`,
      error: !response.ok,
    };
  },
});

export default definePlugin({
  name: "http-get",
  version: "0.1.0",
  apiVersion: "1",
  description: "Example plugin that fetches a URL with a declared network permission.",
  permissions: { filesystem: "none", shell: false, network: true },
  tools: [httpGet],
});
