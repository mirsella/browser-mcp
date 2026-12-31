# Tool modes across three hosts, 2026-12-31

Which catalog should each host get: compact `help` and `dispatch`, one tool per
action, or one tool per action through OpenCode Code Mode?

## Result

Every scored trial completed the order with the correct facts. The modes differ
only in cost and speed.

| Host | Mode | Passed | Seconds | Browser calls | Input tokens | Uncached input | Output tokens | Mean cost |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| OpenCode | Code Mode | 6/6 | 51 (43-78) | 14 | 92,056 | 10,722 | 592 | $0.141 |
| OpenCode | compact | 6/6 | 64 (56-130) | 14 | 122,118 | 10,008 | 703 | $0.152 |
| OpenCode | direct | 6/6 | 55 (51-119) | 11 | 136,802 | 13,278 | 551 | $0.172 |
| Claude Code | compact | 6/6 | 26 (23-28) | 18 | 292,668 | 23,446 | 2,641 | $0.146 |
| Claude Code | direct | 6/6 | 32 (23-38) | 18 | 346,106 | 26,866 | 2,346 | $0.166 |
| Codex | compact | 6/6 | 55 (43-63) | 16 | 152,648 | 15,986 | 644 | not reported |
| Codex | direct | 6/6 | 47 (45-52) | 16 | 142,202 | 16,259 | 613 | not reported |

Values are medians, with the range in parentheses for time. Input tokens are
summed over all model requests in a trial and include cached tokens. Costs are
list-price figures reported by the host. Models differ between hosts, so
compare modes within a host only.

- OpenCode: keep Code Mode as the plugin default. It used 25% fewer input
  tokens than compact and 33% fewer than direct.
- Claude Code: compact cost about 12% less than direct, even though tool search
  defers schemas. Use direct tools there for per-action permission rules, not to
  save context.
- Codex: the ranges overlap, so this shows no clear winner.

## Setup

- Source `045b329` plus the uncommitted typed-result changes made that day,
  debug build, SHA-256 `8a437db113b1275e1c411e693c4347b31544eaf435295f7d7837e5d281afeb9a`.
- OpenCode 2.6.7 and Codex 0.177.4 with `gpt-6.3-astra` at medium reasoning.
  Claude Code 2.1.358 with `claude-sonnet-5-6` and tool search on.
- Codex runs this model in its own Code Mode, so "direct" there means one
  function per action inside Codex's `exec` tool.
- Three trials on each of the two seeds per mode, interleaved, four at a time,
  each with its own browser profile and an otherwise empty tool list. The
  browser skill was part of every prompt.
- One Codex compact trial failed on a model provider outage and was replaced by
  a new trial. No other trial was excluded.
- The transcripts contain no tools besides the browser server and the host's own
  tool search and script tools. A pattern search for reads of scripts, scoring
  data or local files found only page element reads, which the task permits.

## Limits

This is one short shopping task that every mode can finish, so it says nothing
about reliability on hard tasks. It extracts little data, which understates what
Code Mode saves on bulk extraction. Long sessions with many other MCP servers
connected were not tested.
