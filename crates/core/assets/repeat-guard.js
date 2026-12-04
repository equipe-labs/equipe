// A member caught repeating one browser step — a pure step, written into the
// browser host (`browser-host.cjs`) and tested on its own (`browser::tests`).
//
// QA runs drove the browser one model call per step, and some re-read the
// same page or clicked the same thing again and again with nothing changing
// (2026-12-02: about 2,300 browser calls a week, each re-reading 80-130k
// tokens). After a step, the host notes the tool, its arguments and what
// the page is (its address and a fingerprint of its text). The third time
// the same step leaves the same page, the answer is a short "nothing changed"
// instead of the page again: the step did run, and its result is what the
// member already has twice.
const REPEAT_LIMIT = 3;
const REPEAT_KEEP = 12;
const REPEAT_TOOLS = new Set(['browser_snapshot', 'browser_click', 'browser_navigate', 'browser_hover', 'browser_wait_for', 'browser_take_screenshot', 'browser_press_key', 'browser_navigate_back', 'browser_tabs', 'browser_console_messages', 'browser_network_requests']);
const NOTHING_CHANGED = 'Nothing changed: this is the third time this same step left the page exactly as it was. Act differently (another target or input, or run the whole flow as one script with qa_flow if you have it), or finish with what you have.';

function stableArgs(v) {
  if (v === null || typeof v !== 'object') return JSON.stringify(v ?? null);
  if (Array.isArray(v)) return `[${v.map(stableArgs).join(',')}]`;
  return `{${Object.keys(v).sort().map((k) => `${JSON.stringify(k)}:${stableArgs(v[k])}`).join(',')}}`;
}

// The step's answer when it repeats with no change, or null. `history` is the
// lane's own list (kept between calls); `state` what the page is after it.
function repeatStep(history, tool, args, state) {
  if (!REPEAT_TOOLS.has(tool) || typeof state !== 'string' || !state) return null;
  const key = `${tool} ${stableArgs(args)}`;
  history.push({ key, state });
  while (history.length > REPEAT_KEEP) history.shift();
  const same = history.filter((h) => h.key === key && h.state === state).length;
  return same >= REPEAT_LIMIT ? NOTHING_CHANGED : null;
}

// What the page is, in the page: its address and a fingerprint of its text.
const PAGE_STATE = () => {
  const t = document.body ? document.body.innerText : '';
  let h = 2166136261;
  for (let i = 0; i < t.length; i++) { h ^= t.charCodeAt(i); h = Math.imul(h, 16777619); }
  return `${location.href}\n${t.length}:${(h >>> 0).toString(36)}`;
};
