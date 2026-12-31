---
name: browser-automation
description: Drives a real Chromium browser to read rendered pages, fill forms, click through flows, take screenshots, and inspect console or network traffic. Use for sites that need JavaScript, a login, or interaction, for verifying a web UI, or when plain HTTP fetching returns empty or blocked pages.
---

# Browser Automation

Common actions: `new_page({ url })`, `navigate_page({ url })` (or
`{ type: "back" }`), `take_snapshot({ find, interactive, maxLines })`,
`click({ uid })`, `fill({ uid, value })`, `fill_form({ elements: [{ uid, value }] })`,
`press_key({ key })`, `wait_for({ text: ["…"] })`,
`evaluate_script({ function: "() => …" })`, `take_screenshot()`,
`list_pages()`, `close_page({ page })`.

With only `help` and `dispatch` tools, call help with an action name for its
schema. `batch` (that mode only) runs up to 8 known steps and stops at the first
error; never replay a partial batch blindly. Codex subagents share their
parent's tabs, so coordinate with explicit `page` handles.

## Keep context small

Every result you return lands in context; snapshots and network lists are large.

- Extract with `evaluate_script` and return only the fields you need, for
  example `() => [...document.querySelectorAll(".item")].map(e => ({name: e.querySelector("h2")?.innerText, price: e.querySelector(".price")?.innerText}))`.
- When you call the tools from code, filter results there and return a summary.
  `evaluate_script` gives `{value}`, `list_pages` gives `{pages}`, and the
  console and network lists give `{messages}` / `{requests}` plus
  `hasNextPage`. Check `notes` when present. Other tools return text.
- Scope snapshots with `find` (text search), `within` (a UID), `interactive`,
  `diff`, or `maxLines` (default 300). Don't take a full snapshot again just to
  find one element.
- Console and network lists default to 50 entries; filter or paginate them.
  Export large bodies to files instead of reading them inline.

## Working a page

1. Reuse the current page. Use `new_page` only for parallel work (default limit
   5) and close the pages you opened when you finish. `list_pages` shows your
   `p1`, `p2` and so on; `page` on an action targets one without switching.
2. Take a snapshot before acting, and copy UIDs exactly. UIDs expire after
   navigation; take a new snapshot when one is missing.
3. Fill several inputs with
   `fill_form({ elements: [{ uid, value }] })`. Values are strings, and selects
   take the displayed option text.
4. Scroll with `press_key` (`PageDown`, `End`). Use `wait_for` for an expected
   text instead of guessing at delays.
5. Check the result on the page: a successful call doesn't prove the effect.
   Stop once the page shows what was asked for.

## Users, errors, secrets

- Logins, CAPTCHAs or anything only the user can do: call `handoff` with
  `mode: "start"`, end your turn, and after the user confirms, call `handoff`
  with `mode: "finish"` and take a new snapshot.
- `status` reports state without launching anything. An interrupted action may
  already have run, so check the page before you retry it.
- `fill_secret` (when configured) types a named secret into an input UID on an
  allowed HTTPS origin. Never read the value back.
- Recording tools appear only when enabled. Stop recordings before cleanup.
