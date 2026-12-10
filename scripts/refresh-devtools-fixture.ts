// Regenerates tests/fixtures/chrome-devtools-mcp.json from the pinned
// DEVTOOLS_PACKAGE in src/main.rs. Run after changing the pin:
//   bun scripts/refresh-devtools-fixture.ts
import { readFileSync, writeFileSync } from "node:fs";

const root = new URL("..", import.meta.url).pathname;
const pin = readFileSync(`${root}src/main.rs`, "utf8").match(/const DEVTOOLS_PACKAGE: &str = "(chrome-devtools-mcp@([^"]+))";/);
if (!pin) throw new Error("DEVTOOLS_PACKAGE not found in src/main.rs");
const [, pkg, version] = pin;

// Same tool-shaping flags the broker passes (src/main.rs), so conditional tools
// such as get_tab_id are present; --headless/--isolated avoid touching a real profile.
const child = Bun.spawn(["bunx", "-y", pkg, "--headless", "--isolated", "--page-id-routing", "--experimental-interop-tools", "--experimental-structured-content", "--no-usage-statistics", "--no-performance-crux", "--redact-network-headers"], { stdin: "pipe", stdout: "pipe", stderr: "ignore" });

const lines = child.stdout.pipeThrough(new TextDecoderStream()).getReader();
let buffer = "";
async function response(id: number) {
  for (;;) {
    const end = buffer.indexOf("\n");
    if (end >= 0) {
      const message = JSON.parse(buffer.slice(0, end));
      buffer = buffer.slice(end + 1);
      if (message.id === id) {
        if (message.error) throw new Error(JSON.stringify(message.error));
        return message.result;
      }
      continue;
    }
    const { value, done } = await lines.read();
    if (done) throw new Error(`${pkg} exited before answering request ${id}`);
    buffer += value;
  }
}
const send = (message: object) => child.stdin.write(`${JSON.stringify({ jsonrpc: "2.0", ...message })}\n`);

try {
  send({ id: 1, method: "initialize", params: { protocolVersion: "2025-06-18", capabilities: {}, clientInfo: { name: "fixture", version: "1" } } });
  await response(1);
  send({ method: "notifications/initialized" });
  send({ id: 2, method: "tools/list", params: {} });
  const { tools } = await response(2);
  writeFileSync(`${root}tests/fixtures/chrome-devtools-mcp.json`, `${JSON.stringify({ version, tools }, null, 2)}\n`);
  console.log(`wrote ${tools.length} tools from ${pkg}`);
} finally {
  child.kill();
}
