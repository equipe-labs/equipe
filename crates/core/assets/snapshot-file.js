// A member's page snapshot, saved to a file in its browser's output folder
// like every other page snapshot — a pure step, written into the browser host
// (`browser-host.cjs`) and tested on its own (`browser::tests`).
//
// Playwright's action tools (`browser_navigate`, `browser_click`, …) write the
// page's accessibility tree to `<output>/page-<time>.yml` and answer only a
// link to it (`- [Snapshot](…)`). `browser_snapshot` without a `filename`
// instead answers the whole tree inline, and that answer stays in the
// context of every later turn.
//
// So a `browser_snapshot` that names no file gets `filename: '<auto>'`: the
// name Playwright itself reads as "a file of my choosing in the output
// folder" (`playwright-cli attach` sends it), answered with the same link. A
// name of our own would not do: a relative one is resolved against the
// workspace, not the output folder. `target` and `depth` are kept — a part
// of the page goes to its file the same way — and a `filename` the member
// gave is its own. A blank one (`''`, `'   '`) names no file: Playwright
// would write a file of that name in the workspace.
function snapshotToFile(tool, args) {
  if (tool !== 'browser_snapshot' || (args && String(args.filename ?? '').trim())) return args;
  return { ...(args || {}), filename: '<auto>' };
}
