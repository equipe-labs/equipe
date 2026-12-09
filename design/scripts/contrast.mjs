// npm run contrast — WCAG 2.x contrast for every text/background (4.5:1) and graphic/background (3:1)
// semantic pair, light and dark, from the same tokens the platforms are built from.
// Writes docs/contrast.md; exits 1 if any pair fails, so a token change that breaks AA breaks the build.
import { resolve, write } from './lib.mjs';

const TEXT = 4.5, GFX = 3.0, INFO = 0; // INFO: measured and listed, not a requirement (logos; fills whose label carries the contrast)
const c = (n) => `color.${n}`;
// [foreground, background layers bottom→top, threshold, what it is]
const P = [
  ['text', ['bg'], TEXT, 'body text on page'], ['text', ['surface'], TEXT, 'text on card·field'], ['text', ['raised'], TEXT, 'text on popover·sheet'], ['text', ['sunken'], TEXT, 'text on code·pressed surface'],
  ['muted', ['bg'], TEXT, 'secondary text on page'], ['muted', ['surface'], TEXT, 'secondary text·placeholder on card/field'], ['muted', ['raised'], TEXT, 'secondary text on sheet'], ['muted', ['sunken'], TEXT, 'secondary text on pressed surface (neutral badge)'],
  ['accent', ['bg'], TEXT, 'link·text button on page'], ['accent', ['surface'], TEXT, 'link on card'], ['accent', ['raised'], TEXT, 'link on sheet'],
  ['accent', ['surface', 'accent-bg'], TEXT, 'selected chip·row text (accent on accent-bg)'], ['text', ['surface', 'accent-bg'], TEXT, 'selected row body text'], ['muted', ['surface', 'accent-bg'], TEXT, 'selected row secondary text'],
  ['on-accent', ['accent-fill'], TEXT, 'filled accent text (brand button, badge)'], ['accent-fill', ['bg'], INFO, 'solid accent fill on page (badge, button): identified by its label, on-accent above'], ['accent-fill', ['surface'], INFO, 'solid accent fill on card (badge, button): identified by its label'],
  ['on-action', ['action'], TEXT, 'primary button text'], ['on-action', ['action-hover'], TEXT, 'primary button hover'], ['on-action', ['action-pressed'], TEXT, 'primary button pressed'],
  ['on-err', ['err'], TEXT, 'destructive button text'],
  ['err', ['err-fill'], TEXT, 'soft destructive button text (Deny)'], ['err', ['err-fill-hover'], TEXT, 'soft destructive button hover'], ['err', ['err-fill-pressed'], TEXT, 'soft destructive button pressed'],
  ['text', ['bg', 'hover'], TEXT, 'text on row hover'], ['text', ['surface', 'hover'], TEXT, 'text on row hover inside a card'], ['muted', ['surface', 'hover'], TEXT, 'secondary text on row hover'], ['text', ['bg', 'pressed'], TEXT, 'text on pressed row'], ['accent', ['bg', 'pressed'], TEXT, 'pressed text button'],
  ['ok', ['bg'], TEXT, 'done text on page'], ['work', ['bg'], TEXT, 'in-progress text on page'], ['wait', ['bg'], TEXT, 'your-turn text on page'], ['err', ['bg'], TEXT, 'error text on page'],
  ['ok', ['surface'], TEXT, 'done text on card'], ['work', ['surface'], TEXT, 'in-progress text on card'], ['wait', ['surface'], TEXT, 'your-turn text on card'], ['err', ['surface'], TEXT, 'error text on card'],
  ['ok', ['raised'], TEXT, 'done on sheet'], ['wait', ['raised'], TEXT, 'your turn on sheet'], ['err', ['raised'], TEXT, 'error on sheet (field error text)'],
  ['ok', ['surface', 'ok-bg'], TEXT, 'badge ok (on card)'], ['work', ['surface', 'work-bg'], TEXT, 'badge work (on card)'], ['wait', ['surface', 'wait-bg'], TEXT, 'badge wait (on card)'], ['err', ['surface', 'err-bg'], TEXT, 'badge err (on card)'],
  ['ok', ['bg', 'ok-bg'], TEXT, 'badge ok (on page)'], ['work', ['bg', 'work-bg'], TEXT, 'badge work (on page)'], ['wait', ['bg', 'wait-bg'], TEXT, 'badge wait (on page)'], ['err', ['bg', 'err-bg'], TEXT, 'badge·banner err (on page)'],
  ['on-inverse', ['inverse'], TEXT, 'toast text'], ['inverse-accent', ['inverse'], TEXT, 'toast action'],
  ['focus', ['bg'], GFX, 'focus ring on page'], ['focus', ['surface'], GFX, 'focus ring on card'], ['focus', ['raised'], GFX, 'focus ring on sheet'], ['focus', ['sunken'], GFX, 'focus ring on pressed surface'],
  ['border-strong', ['bg'], GFX, 'field·secondary button border on page'], ['border-strong', ['surface'], GFX, 'field border on card'], ['border-strong', ['raised'], GFX, 'sheet handle·field on sheet'],
  ['accent', ['surface', 'accent-bg'], GFX, 'selected chip border'], ['wait', ['surface'], GFX, 'decision card border (wait)'], ['err', ['surface'], GFX, 'error field border'],
  ['dot', ['bg'], GFX, 'brand dot on page (graphic·logo only)'], ['dot', ['surface'], INFO, 'brand dot on card (logo, exempt under WCAG 1.4.11: equipe blue is 2.9:1 on the dark card)'], ['dot', ['raw.neutral.950'], GFX, 'brand dot on icon tile (void)'],
  // T-699 — the desktop's own surfaces: sidebar, popover, tooltip, switch, reading text, member colours.
  ['prose', ['bg'], TEXT, 'reading text on page'], ['prose', ['raised'], TEXT, 'reading text on card'],
  ['text-soft', ['bg'], TEXT, 'text-soft on page'], ['text-soft', ['raised'], TEXT, 'text-soft on card'], ['text-soft', ['side-selected'], TEXT, 'text-soft on the open sidebar row'],
  ...['side', 'side-hover', 'side-selected', 'popover', 'popover-hover'].flatMap((s) => [['text', [s], TEXT, `text on ${s}`], ['muted', [s], TEXT, `secondary text on ${s}`]]),
  ...['work', 'wait', 'err', 'accent'].flatMap((f) => [['side', 'side-selected'].map((s) => [f, [s], TEXT, `${f} status on ${s}`])].flat()),
  ['on-tooltip', ['tooltip'], TEXT, 'tooltip text'], ['on-tooltip-muted', ['tooltip'], TEXT, 'tooltip key hint'],
  ['switch-knob', ['switch-on'], GFX, 'switch knob on the on track'], ['switch-on', ['surface'], GFX, 'switch on track on card'],
  ...[0, 1, 2, 3, 4, 5, 6, 7].flatMap((i) => [['bg', 'side-selected'].map((s) => [`member-${i}`, [s], TEXT, `member colour ${i} as words on ${s}`])].flat()),
];

const lin = (v) => { v /= 255; return v <= 0.03928 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4; };
const lum = ({ r, g, b }) => 0.2126 * lin(r) + 0.7152 * lin(g) + 0.0722 * lin(b);
const over = (top, bot) => ({ r: top.r * top.a + bot.r * (1 - top.a), g: top.g * top.a + bot.g * (1 - top.a), b: top.b * top.a + bot.b * (1 - top.a), a: 1 });
const ratio = (a, b) => { const [x, y] = [lum(a), lum(b)].sort((p, q) => q - p); return (x + 0.05) / (y + 0.05); };
const hex = ({ r, g, b }) => '#' + [r, g, b].map((x) => Math.round(x).toString(16).padStart(2, '0')).join('').toUpperCase();

let fails = 0, total = 0;
const lines = ['# Contrast table — semantic token pairs (WCAG 2.x AA)', '',
  'Regenerated by `npm run contrast` (`scripts/contrast.mjs`, read straight from the tokens in `tokens/*.json`). Text 4.5:1, graphics (focus ring·border·dot·icon) 3:1. Translucent surfaces are composited over the layer beneath before measuring (`a + b` in the "Background" column is b laid over a).',
  'The disabled state (`opacity.disabled` 0.4) is a WCAG 1.4.3 exception and is left out.', ''];
for (const mode of ['light', 'dark']) {
  const t = Object.fromEntries((await resolve('web', mode)).map((x) => [x.name, x.value]));
  const get = (n) => { const v = t[c(n)] ?? t['color.' + n]; if (!v) throw new Error('no token ' + n); return v; };
  lines.push(`## ${mode === 'light' ? 'Light' : 'Dark'}`, '', '| Foreground | Background | Contrast | Needed | Result | Use |', '|---|---|---|---|---|---|');
  for (const [fg, bgs, th, use] of P) {
    let bg = { ...get(bgs[0]), a: 1 };
    // A base layer that is itself translucent never occurs; overlays sit on top of the first layer.
    for (const o of bgs.slice(1)) bg = over(get(o), bg);
    const f = get(fg);
    const fgc = f.a < 1 ? over(f, bg) : f;
    const r = ratio(fgc, bg);
    const ok = r >= th; if (th) { total++; if (!ok) fails++; }
    lines.push(`| \`${fg}\` ${f.hex} | ${bgs.map((b) => '`' + b + '`').join(' + ')} ${hex(bg)} | ${r.toFixed(2)}:1 | ${th ? th + ':1' : 'info'} | ${th ? (ok ? '✅' : '❌') : 'ℹ️'} | ${use} |`);
  }
  lines.push('');
}
lines.push(`**Total: ${fails} of ${total} pairs below threshold.**`, '');
write('docs/contrast.md', lines.join('\n'));
console.log(`contrast: ${total} pairs, ${fails} below threshold -> docs/contrast.md`);
if (fails) { console.error(lines.filter((l) => l.includes('❌')).join('\n')); process.exit(1); }
