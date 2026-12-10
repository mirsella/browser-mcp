import { expect, spyOn, test } from "bun:test";
import plugin from "../plugin/browser-routing";
async function setup(options = {}, existing?: any, mcpList?: () => Promise<any>) {
  const hooks: Record<string, Function> = {};
  let registration = existing;
  let reloads = 0;
  const skills: any[] = [];
  let transform: Function;
  const connected = async () => ({data:[{name:"browser",status:{status:"connected"}}]});
  const editor = { get: () => existing, set: (_name: string, value: unknown) => { registration = value; } };
  const cleanup = await plugin.setup({ options,
    mcp: { transform: async (fn: Function) => { transform = fn; fn(editor); }, reload: async () => { reloads++; transform(editor); }, list: mcpList ?? connected },
    skill: { transform: async (fn: Function) => fn({add: (skill: unknown) => skills.push(skill)}) },
    session: { hook: async (name: string, fn: Function) => { hooks[name] = fn; } },
    event: { subscribe: async function* () {} },
  } as any);
  await hooks.prompt?.();
  return { hooks, registration, skills, cleanup, get reloads() { return reloads; } };
}
test("registers native MCP, skill and session routing", async () => {
  const h = await setup();
  try {
    expect(h.registration.type).toBe("local");
    expect(h.registration.codemode).toBe(true);
    expect(h.registration.command.at(-1)).toBe("--direct-tools");
    expect(h.registration.timeout.execution).toBe(600000);
    expect(h.skills.length).toBeGreaterThan(0);
    // Session identity travels in MCP _meta; strict schemas reject extra arguments.
    const output = { args: { page: "p1" } };
    await h.hooks["execute.before"]?.({ tool: "browser_list_pages", sessionID: "s1" }, output);
    expect(output.args).toEqual({ page: "p1" });
  } finally { await h.cleanup?.(); }
});
test("opting out of Code Mode keeps compact native tools", async () => {
  const h = await setup({codemode:false});
  try {
    expect(h.registration.codemode).toBe(false);
    expect(h.registration.command.length).toBe(1);
  } finally { await h.cleanup?.(); }
});
test("compactTools overrides the Code Mode default either way", async () => {
  for (const [options, compact] of [[{compactTools:true}, true], [{codemode:false, compactTools:false}, false]] as const) {
    const h = await setup(options);
    try { expect(h.registration.command.length === 1).toBe(compact); }
    finally { await h.cleanup?.(); }
  }
});
test("disabled adapters do not register skills", async () => {
  const h = await setup({enabled:false});
  try { expect(h.registration.disabled).toBe(true); expect(h.skills).toEqual([]); }
  finally { await h.cleanup?.(); }
});
test("invalid options and conflicting registration fail explicitly", async () => {
  await expect(setup({compactTools:"yes"})).rejects.toThrow("boolean");
  await expect(setup({codemode:"yes"})).rejects.toThrow("boolean");
  await expect(setup({}, {type:"remote",url:"https://example.test"})).rejects.toThrow("incompatible");
});

test("recovery stays quiet until the browser server has been seen", async () => {
  let listing: any[] = [];
  const errors = spyOn(console, "error").mockImplementation(() => {});
  const h = await setup({}, undefined, async () => ({data: listing}));
  try {
    // Never listed: recovery runs on every prompt but logs nothing.
    await h.hooks.prompt();
    await h.hooks.prompt();
    expect(errors).toHaveBeenCalledTimes(0);
    // Seen then gone: a genuine regression is still reported.
    listing = [{name:"browser",status:{status:"connected"}}];
    await h.hooks.prompt();
    expect(errors).toHaveBeenCalledTimes(0);
    listing = [];
    await h.hooks.prompt();
    expect(errors).toHaveBeenCalledTimes(1);
  } finally { errors.mockRestore(); await h.cleanup?.(); }
});

test("prompts and disposal finish while adapter recovery is stalled", async () => {
  const { promise, resolve } = Promise.withResolvers<any>();
  const originalTimeout = globalThis.setTimeout;
  const deadlines = spyOn(globalThis, "setTimeout").mockImplementation(
    ((handler: any, delay: any, ...args: any[]) =>
      originalTimeout(handler, delay === 5_000 ? 0 : delay, ...args)) as typeof setTimeout,
  );
  let h: Awaited<ReturnType<typeof setup>> | undefined;
  try {
    h = await setup({}, undefined, () => promise);
    const started = Date.now();
    await h.hooks.prompt();
    expect(Date.now() - started).toBeLessThan(5_000);
    expect(h.reloads).toBe(0);
    await h.cleanup?.();
  } finally {
    resolve({ data: [] });
    await h?.cleanup?.();
    deadlines.mockRestore();
  }
});
