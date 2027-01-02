//! Локальная панель настроек и пошаговый Мастер без внешних зависимостей.

pub const INDEX_HTML: &str = r##"<!DOCTYPE html>
<html lang="ru">
<head>
<meta charset="UTF-8" />
<meta name="viewport" content="width=device-width, initial-scale=1.0" />
<title>OpenKKM — Настройки кассового сервера</title>
<style>
  :root {
    --font-sans: system-ui, -apple-system, "Segoe UI", Roboto, sans-serif;
    --font-mono: ui-monospace, "SF Mono", Consolas, monospace;
    --input-bg: var(--surface);
    --btn-bg: var(--surface);
    --accent-ring: rgba(37,99,235,.22);
    color-scheme: light;
    --bg: #fafaf8;
    --surface: #ffffff;
    --subtle: #f3f2ee;
    --ink: #141518;
    --muted: #5c606b;
    --line: #e5e4df;
    --line-strong: #d3d1c9;
    --accent: #2563eb;
    --accent-hover: #1e40af;
    --link: #1d4ed8;
    --accent-tint: rgba(29,78,216,.08);
    --accent-tint-hover: rgba(29,78,216,.14);
    --ok: #15803d;
    --ok-tint: rgba(21,128,61,.10);
    --warn: #b45309;
    --warn-tint: rgba(180,83,9,.10);
    --err: #b91c1c;
    --err-tint: rgba(185,28,28,.10);
    --code-bg: #111318;
    --code-fg: #e6e8ee;
    --fill: #2563eb;
    --fill-hover: #1e40af;
    --fill-ok: #15803d;
    --fill-ok-hover: #166534;
    --r: 12px;
    --s1: 4px; --s2: 8px; --s3: 12px; --s4: 16px; --s5: 20px; --s6: 24px;
  }
  :root[data-theme="dark"] {
    --bg: #0d0e11;
    --surface: #14161b;
    --subtle: #1a1d24;
    --ink: #f2f3f5;
    --muted: #9aa0ad;
    --line: #252832;
    --line-strong: #353947;
    color-scheme: dark;
    --input-bg: var(--bg);
    --btn-bg: var(--subtle);
    --accent-ring: rgba(59,130,246,.3);
    --accent: #3b82f6;
    --accent-hover: #2563eb;
    --link: #60a5fa;
    --accent-tint: rgba(37,99,235,.16);
    --accent-tint-hover: rgba(37,99,235,.22);
    --ok: #4ade80;
    --ok-tint: rgba(74,222,128,.12);
    --warn: #fbbf24;
    --warn-tint: rgba(251,191,36,.12);
    --err: #f87171;
    --err-tint: rgba(248,113,113,.12);
    --code-bg: #090a0d;
    --code-fg: #e6e8ee;
  }
  * { box-sizing: border-box; }
  body {
    margin: 0;
    font: 14px/1.55 var(--font-sans);
    background: var(--bg);
    color: var(--ink);
    -webkit-font-smoothing: antialiased;
  }
  a { color: var(--link); text-decoration: none; }
  a:hover { text-decoration: underline; }

  button, input, select, textarea, table { font: 14px/1.45 var(--font-sans); }
  small { font-size: 12.5px; }
  /* Верхняя панель */
  .topbar {
    position: sticky; top: 0; z-index: 30;
    background: color-mix(in srgb, var(--surface) 92%, transparent);
    backdrop-filter: blur(12px);
    border-bottom: 1px solid var(--line);
    padding: 0 var(--s6); height: 56px;
    display: flex; align-items: center; justify-content: space-between; gap: var(--s3);
  }
  .brand { min-width: 0; display: flex; align-items: center; gap: var(--s3); }
  .mark { flex: none;
    width: 28px; height: 28px; border-radius: 7px;
    background: var(--ink); color: var(--bg);
    display: grid; place-items: center; font-weight: 700; font-size: 11px;
    position: relative;
  }
  .mark::after {
    content: ""; position: absolute; right: -3px; bottom: -3px;
    width: 8px; height: 8px; box-sizing: content-box; border-radius: 50%; background: var(--ok);
    border: 2px solid var(--surface);
  }
  .brand-title { font-weight: 700; font-size: 15px; }
  .narrow { display: none; }

  .btn {
    display: inline-flex; align-items: center; justify-content: center; gap: var(--s2);
    width: auto; max-width: 100%; min-height: 38px; padding: 8px 14px; border-radius: 8px;
    border: 1px solid var(--line); background: var(--btn-bg); color: var(--ink);
    font: 600 13.5px/1.2 var(--font-sans); text-align: center; cursor: pointer;
    transition: border-color .14s ease, background .14s ease;
  }
  .btn:hover { background: var(--accent-tint); border-color: var(--line-strong); text-decoration: none; }
  :is(.btn, .step-pill, .nav-item, .nav-toggle, summary, a):focus-visible, .switch input:focus-visible + .slider {
    outline: 2px solid var(--accent); outline-offset: 2px;
  }
  .btn:disabled { opacity: 0.55; cursor: not-allowed; }
  .btn.primary { background: var(--fill); border-color: var(--fill); color: #fff; }
  .btn.primary:hover { background: var(--fill-hover); border-color: var(--fill-hover); }
  .btn.tint { background: var(--accent-tint); border-color: var(--accent); color: var(--link); }
  .btn.tint:hover { background: var(--accent-tint-hover); border-color: var(--accent); }
  .btn.ok { background: var(--fill-ok); border-color: var(--fill-ok); color: #fff; }
  .btn.ok:hover { background: var(--fill-ok-hover); border-color: var(--fill-ok-hover); }
  .btn.warn { color: var(--warn); border-color: var(--warn); background: var(--warn-tint); }
  .btn.warn:hover { background: #92400e; color: #fff; }
  .btn.danger { color: var(--err); border-color: var(--err); background: var(--err-tint); }
  .btn.danger:hover { background: #b91c1c; color: #fff; }
  .btn.sm { min-height: 32px; padding: 6px 11px; font-size: 12.5px; border-radius: 7px; }
  .spaced { margin-bottom: var(--s4); }
  .stack { display: grid; gap: var(--s4); min-width: 0; }
  .stack > * { margin: 0 !important; }
  .grow { flex: 1; min-width: 0; }
  .actions { display: flex; align-items: center; gap: var(--s2); flex-wrap: wrap; }
  :is(.btn, .nav-item, .nav-toggle, .fold > summary, .update, .title) svg {
    width: 16px; height: 16px; flex: none; stroke: currentColor; fill: none;
    stroke-width: 1.7; stroke-linecap: round; stroke-linejoin: round;
  }
  :is(.update, .title) svg.up-ico { width: 24px; height: 24px; color: var(--link); }
  [aria-expanded="true"] > .chev, details[open] > summary .chev { transform: rotate(180deg); }

  .shell {
    max-width: 1180px; margin: var(--s6) auto 48px; padding: 0 var(--s5);
    display: grid; grid-template-columns: 220px minmax(0, 1fr); gap: var(--s5); align-items: start;
  }
  .shell > section { min-width: 0; max-width: 100%; }
  .update {
    grid-column: 1 / -1; display: flex; align-items: center; gap: var(--s4);
    padding: var(--s4) var(--s5); background: var(--accent-tint);
    border: 1px solid var(--accent); border-radius: var(--r);
  }
  .update h3 { margin: 0; font-size: 15px; line-height: 1.4; }
  .update p { margin: 0; }

  .sidebar {
    position: sticky; top: 76px;
    background: var(--surface); border: 1px solid var(--line); border-radius: var(--r);
    padding: var(--s2);
  }
  .nav-toggle { display: none; }
  .nav-item {
    width: 100%; display: flex; align-items: center; gap: var(--s2);
    padding: 8px 12px; border-radius: 8px; border: 1px solid transparent; background: transparent;
    color: var(--muted); font: 600 14px/1.3 var(--font-sans); cursor: pointer; text-align: left;
    margin-bottom: 2px; text-decoration: none;
  }
  .nav-item:hover { background: var(--subtle); color: var(--ink); text-decoration: none; }
  .nav-item.active { background: var(--subtle); color: var(--ink); border-color: var(--line); }
  .nav-sep { height: 1px; background: var(--line); margin: var(--s2); }

  .card, .item-card, .wiz-card, .wizard-card, .cand-card, .scan-box, .wiz-ok-row {
    background: var(--surface); border: 1px solid var(--line); border-radius: var(--r);
    padding: var(--s4) var(--s5); min-width: 0; max-width: 100%; overflow: hidden;
  }
  .card, .wizard-card { padding: var(--s5); }
  .card, .fold { margin-bottom: var(--s4); }
  .cand-card { margin-bottom: var(--s3); }
  .card.accent { border-color: var(--accent); }
  .wiz-card, .item-card { display: flex; flex-direction: column; gap: var(--s4); background: var(--bg); }
  :is(.wiz-card, .item-card, .cmd-card, .field) > .btn { align-self: flex-start; }
  .wiz-card + .wiz-card, .callout > .item-card { margin-top: var(--s3); }
  .wiz-card { overflow-wrap: anywhere; }
  .wiz-card > p, .wiz-card > h3 { margin: 0; }
  .wiz-card h3, .wiz-action-card h3, .fold h3 { font-size: 15px; line-height: 1.4; font-weight: 600; }
  .card h2, .wiz-title, .group { font-size: 20px; line-height: 1.3; font-weight: 700; letter-spacing: -.015em; }
  .group { margin: var(--s6) 0 var(--s3); font-size: 15px; }
  .card-head {
    display: flex; align-items: flex-start; justify-content: space-between; gap: var(--s4); flex-wrap: wrap;
    margin-bottom: var(--s4);
  }
  .card h2 { margin: 0; }
  .card p.sub { margin: var(--s1) 0 0; color: var(--muted); font-size: 13px; }
  .title { display: flex; align-items: flex-start; gap: var(--s3); }

  .fold { background: var(--surface); border: 1px solid var(--line); border-radius: var(--r); min-width: 0; }
  .fold > summary {
    display: flex; align-items: center; gap: var(--s3); padding: var(--s4) var(--s5);
    border-radius: var(--r); cursor: pointer; list-style: none;
  }
  .fold > summary::-webkit-details-marker { display: none; }
  .fold h3, .fold > summary p { margin: 0; }
  .fold-body { padding: 0 var(--s5) var(--s5); }

  .rows { border: 1px solid var(--line); border-radius: 10px; background: var(--bg); }
  .row { display: flex; align-items: center; justify-content: space-between; gap: var(--s4); padding: var(--s3) var(--s4); }
  .row + .row { border-top: 1px solid var(--line); }
  .row b { font-weight: 600; }
  .row .meta { display: block; }
  label.row { cursor: pointer; }

  .badge {
    display: inline-flex; align-items: center; gap: 5px; flex: none;
    padding: 2px 9px; border-radius: 999px; font-size: 12.5px; font-weight: 600;
    border: 1px solid var(--line); background: var(--subtle); color: var(--muted);
  }
  .badge.ok { background: var(--ok-tint); color: var(--ok); border-color: transparent; }
  .badge.warn { background: var(--warn-tint); color: var(--warn); border-color: transparent; }
  .badge.err { background: var(--err-tint); color: var(--err); border-color: transparent; }
  .badge.info { background: var(--accent-tint); color: var(--link); border-color: transparent; }

  .alert-bar {
    border: 1px solid var(--line); border-left: 3px solid var(--warn);
    background: var(--warn-tint); border-radius: 8px; padding: var(--s3) var(--s4);
    margin-bottom: var(--s4); font-size: 13px; overflow-wrap: anywhere;
  }
  .item-card > .alert-bar, .alert-bar.flat { margin: 0; }
  .alert-bar .actions { margin-top: var(--s3); }
  .alert-bar.error { border-left-color: var(--err); background: var(--err-tint); }
  .alert-bar b { display: block; margin-bottom: 2px; }
  .alert-head { display: flex; align-items: flex-start; justify-content: space-between; gap: 6px 12px; flex-wrap: wrap; margin-bottom: 4px; }
  .alert-head b { margin: 0; font-size: 14px; min-width: 0; }
  .alert-head .badge { flex: none; background: var(--surface); }
  .alert-steps { margin: 6px 0 0; padding-left: 20px; }
  .alert-steps li + li { margin-top: 2px; }
  .alert-more { margin: 0 0 14px; font-size: 13px; }
  .badges { display: flex; gap: 6px; flex-wrap: wrap; }

  .callout {
    background: var(--subtle); border: 1px solid var(--line); border-left: 3px solid var(--line-strong);
    border-radius: 8px; padding: var(--s3) var(--s4); font-size: 13px; color: var(--muted); margin: var(--s3) 0;
  }
  .callout .actions { margin-top: var(--s3); }
  .item-card > .callout, .grid-list > .callout { margin: 0; }
  .callout b { color: var(--ink); }
  .callout.ok { border-left-color: var(--ok); }
  .callout.warn { border-left-color: var(--warn); }

  .grid-list { display: grid; grid-template-columns: minmax(0, 1fr); gap: var(--s3); min-width: 0; }
  .dev-head { display: flex; align-items: flex-start; gap: var(--s3); }
  .dev-head h3 { margin: 0; font-size: 15px; line-height: 1.4; font-weight: 600; overflow-wrap: anywhere; }
  .dev-more { padding-top: var(--s4); border-top: 1px solid var(--line); }
  .item-card > div:empty { display: none; }
  .item-row { display: flex; align-items: center; justify-content: space-between; gap: 10px; flex-wrap: wrap; min-width: 0; }
  .item-card > .item-title { flex: none; }
  .item-title { font-weight: 600; font-size: 15px; display: flex; align-items: center; gap: 8px; flex-wrap: wrap; flex: 1 1 220px; min-width: 0; }
  .meta { font-size: 12.5px; color: var(--muted); overflow-wrap: anywhere; word-break: break-word; min-width: 0; }
  code {
    font: 12.5px/1.4 var(--font-mono);
    overflow-wrap: anywhere; word-break: break-word;
  }
  .log-tools,.log-row {display:flex;align-items:center;gap:10px;flex-wrap:wrap;padding:12px 0}
  .log-tools input[type=search] {flex:1;min-width:180px}
  .log-tools label {cursor:pointer;display:flex;align-items:center;gap:var(--s2)}
  .log-row {border-top:1px solid var(--line);font-size:13px;font-variant-numeric:tabular-nums}
  .log-row time,.log-row small {color:var(--muted)}
  .log-row .badge {min-width:56px;justify-content:center}
  .log-body {flex:1 1 270px;line-height:1.55;overflow-wrap:anywhere}
  .log-body b {display:block}
  #log-lines-box {min-width:0;overflow-wrap:anywhere}
  #log-lines-box.raw {white-space:pre-wrap;font:12.5px/1.7 var(--font-mono)}
  #log-more {margin:14px auto}
  #log-more[hidden] {display:none}
  .cmd-card {
    margin-top: 6px; padding: 12px 14px; border-radius: 9px;
    border: 1px solid var(--line); background: var(--surface);
    display: flex; flex-direction: column; gap: 10px; min-width: 0;
  }
  .cmd-card.ok { border-left: 3px solid var(--ok); }
  .cmd-card.err { border-left: 3px solid var(--err); }
  .cmd-card-head { display: flex; align-items: center; justify-content: space-between; gap: 8px; flex-wrap: wrap; }
  .cmd-card-title { font-weight: 600; font-size: 15px; display: flex; align-items: center; gap: 8px; flex-wrap: wrap; }
  .kv-grid {
    display: grid; grid-template-columns: repeat(auto-fit, minmax(175px, 1fr)); gap: 8px 14px;
    padding: 8px 10px; border-radius: 8px; background: var(--bg); border: 1px solid var(--line);
  }
  .kv-item { min-width: 0; }
  .kv-label { font-size: 12.5px; color: var(--muted); text-transform: uppercase; letter-spacing: .03em; }
  .kv-val { font-size: 13px; font-weight: 600; color: var(--ink); overflow-wrap: anywhere; }
  .slip-box {
    margin: 0; padding: 10px 12px; border-radius: 8px;
    background: var(--subtle); border: 1px solid var(--line); color: var(--ink);
    font: 12.5px/1.45 var(--font-mono);
    white-space: pre-wrap; overflow-wrap: anywhere; max-height: 240px; overflow: auto;
  }

  .form-grid { display: grid; grid-template-columns: repeat(2, minmax(0, 1fr)); align-items: start; gap: 14px 16px; margin-bottom: 14px; }
  @media (max-width: 720px) { .form-grid { grid-template-columns: minmax(0, 1fr); } }
  .field { display: flex; flex-direction: column; min-width: 0; margin-bottom: 14px; }
  .form-grid > .field { margin-bottom: 0; }
  .item-card > .form-grid { margin-bottom: 0; }
  @supports (grid-template-rows: subgrid) {
    .form-grid > .field, .form-grid > label {
      display: grid; grid-row: span 2; grid-template-rows: subgrid; grid-template-columns: minmax(0, 1fr);
      row-gap: 0; align-items: start;
    }
    .form-grid > .field:has(> :nth-child(3)) { grid-row: span 3; }
  }
  .field label, .form-grid > label { font-size: 13px; font-weight: 500; color: var(--muted); }
  .field label { margin-bottom: 6px; }
  .form-grid > label { display: grid; min-width: 0; }
  .form-grid > label > :is(input, select) { margin-top: 6px; }
  .field > .meta { margin-top: 6px; }
  :where(input:not([type=checkbox],[type=radio],[type=hidden]), select, textarea) {
    box-sizing: border-box; min-width: 0; max-width: 100%; height: 40px; padding: 0 12px;
    border: 1px solid var(--line); border-radius: 8px; background: var(--input-bg); color: var(--ink);
  }
  :is(input:not([type=checkbox],[type=radio]), textarea, select):focus {
    outline: none; border-color: var(--accent); box-shadow: 0 0 0 3px var(--accent-ring);
  }
  textarea { height: auto; min-height: 88px; padding: 10px 12px; font: 14px/1.45 var(--font-sans); resize: vertical; }
  textarea.code, #sec-origins { width: 100%; font-family: var(--font-mono); }
  #pr-lmchz-user, #pr-lmchz-pass { flex: 1; }
  #log-file-select { flex: 0 1 240px; }
  .result-lines { margin-top: 6px; display: grid; gap: 3px; font-size: 13px; }
  .technical { cursor: pointer; font-size: 12.5px; color: var(--muted); font-weight: 600; }
  .success { color: var(--ok); font-weight: 600; }
  pre.out {
    background: var(--code-bg); color: var(--code-fg); border: 1px solid var(--line);
    padding: 12px 14px; border-radius: 8px; font: 12.5px/1.45 var(--font-mono);
    overflow: auto; max-height: 300px; white-space: pre-wrap; margin: 10px 0 0;
  }

  .switch { position: relative; width: 40px; height: 22px; flex: none; }
  .switch input { position: absolute; inset: 0; width: 100%; height: 100%; margin: 0; opacity: 0; cursor: pointer; }
  .slider { position: absolute; inset: 0; background: var(--line-strong); border-radius: 999px; transition: .18s; pointer-events: none; }
  .slider::before {
    content: ""; position: absolute; left: 3px; top: 3px; width: 16px; height: 16px;
    border-radius: 50%; background: #fff; transition: .18s;
  }
  .switch input:checked + .slider { background: var(--fill-ok); }
  .switch input:checked + .slider::before { transform: translateX(18px); }
  .switch input:disabled { cursor: not-allowed; }
  .switch input:disabled + .slider { opacity: .55; }
  label.row:has(input:disabled) { cursor: default; }

  /* Сообщение внутри рамки настроек, под строкой, к которой оно относится. */
  .row-note { margin: 0 var(--s4) var(--s4); }
  .row-note + .row { border-top: 1px solid var(--line); }
  .row-note code { display: block; margin: var(--s1) 0 var(--s2); }

  .wizard-wrap { max-width: 820px; margin: var(--s6) auto 48px; padding: 0 var(--s5); }
  .stepper {
    display: grid; grid-template-columns: repeat(5, minmax(0, 1fr)); gap: 8px; margin-bottom: 14px;
  }
  @media (max-width: 640px) { .stepper { grid-template-columns: repeat(2, 1fr); } }
  .step-pill {
    display: grid; place-items: center; overflow-wrap: anywhere; text-align: center; padding: 8px 6px; border-radius: 8px; font-size: 12.5px; font-weight: 600;
    background: var(--subtle); color: var(--muted); border: 1px solid var(--line); cursor: pointer;
  }
  .step-pill.active { background: var(--accent-tint); color: var(--link); border-color: var(--accent); }
  .step-pill.done { background: var(--ok-tint); color: var(--ok); border-color: transparent; }
  .wiz-title { margin: 0 0 6px; letter-spacing: -.02em; }
  .wiz-lead { margin: 0 0 18px; color: var(--muted); font-size: 14px; }
  .wiz-footer {
    display: flex; align-items: center; justify-content: space-between; gap: 12px; flex-wrap: wrap;
    margin-top: 14px; padding-top: 14px; border-top: 1px solid var(--line);
  }
  .wiz-footer .primary { margin-left: auto; }
  .wiz-footer .btn:first-child { margin-right: auto; }
  .cand-card {
    display: flex; align-items: flex-start; gap: 12px;
    background: var(--bg);
  }
  .cand-card.selected { border-color: var(--accent); background: var(--accent-tint); }
  .cand-hit { flex: none; display: grid; place-items: center; margin-top: 2px; cursor: pointer; }
  .cand-check { width: 18px; height: 18px; accent-color: var(--accent); margin: 0; cursor: pointer; }
  .cand-body { flex: 1; min-width: 0; overflow-wrap: anywhere; }
  .label-row { display: flex; gap: 8px; align-items: center; margin-top: 8px; flex-wrap: wrap; }
  .label-row input { flex: 1 1 220px; }

  .wiz-ok-row {
    display: flex; align-items: center; justify-content: space-between; gap: 12px; flex-wrap: wrap;
    background: var(--bg);
  }
  .wiz-ok-left { display: flex; align-items: center; gap: 10px; font-weight: 600; font-size: 14px; }
  .dot-ok { width: 8px; height: 8px; border-radius: 50%; background: var(--ok); flex: none; }
  .wiz-action-card {
    background: var(--bg); border: 1px solid color-mix(in srgb, var(--warn) 45%, var(--line));
    border-left: 4px solid var(--warn); border-radius: 10px; padding: 16px 18px;
  }
  .wiz-action-card h3 { margin: 0 0 6px; letter-spacing: -.01em; }
  .wiz-action-card p { margin: 0 0 12px; font-size: 14px; color: var(--muted); }
  .wiz-steps { margin: 0 0 14px; padding-left: 18px; font-size: 14px; color: var(--ink); }
  .wiz-steps li { margin: 5px 0; }
  .wiz-steps .hint { color: var(--muted); }

  .scan-box { background: var(--bg); }
  .scan-head { flex-wrap: wrap; display: flex; align-items: center; justify-content: space-between; gap: 12px; margin-bottom: 10px; }
  .scan-title { display: flex; align-items: center; gap: 10px; font-weight: 600; font-size: 15px; }
  .spinner {
    display: inline-block; vertical-align: -3px; margin-right: 6px;
    width: 17px; height: 17px; border-radius: 50%;
    border: 2px solid var(--line-strong); border-top-color: var(--accent);
    animation: okkm-spin .75s linear infinite; flex: none;
  }
  @keyframes okkm-spin { to { transform: rotate(360deg); } }
  .prog-track {
    width: 100%; height: 6px; border-radius: 999px; background: var(--subtle);
    overflow: hidden; margin-bottom: 10px;
  }
  .prog-fill {
    height: 100%; width: 10%; border-radius: 999px; background: var(--accent);
    transition: width .35s ease;
  }

  .tab-pane { display: none; }
  .tab-pane.active { display: block; }
  .hidden { display: none !important; }
  .link-list { display: flex; gap: 8px; flex-wrap: wrap; margin-top: 4px; }
  .toast {
    position: fixed; right: 20px; bottom: 20px; z-index: 99;
    background: var(--ink); color: var(--bg); padding: 10px 15px; border-radius: 8px;
    font-size: 13px; font-weight: 600; display: none;
  }
  .toast.show { display: block; }
  footer {
    text-align: center; color: var(--muted); font-size: 12.5px;
    padding: var(--s3) var(--s4) var(--s6); border-top: 1px solid var(--line);
  }
  .help-actions { display: flex; flex-wrap: wrap; gap: 8px; min-width: 0; }
  .help-actions .btn { white-space: normal; }
  #help-search { width: 100%; }
  @media (max-width: 860px) {
    .shell { grid-template-columns: minmax(0, 1fr); }
    .sidebar { position: static; padding: 0; }
    .nav-toggle {
      display: flex; align-items: center; gap: var(--s2); width: 100%; min-height: 46px;
      padding: 0 var(--s4); border: 0; border-radius: var(--r); background: transparent;
      color: var(--ink); font: 600 14px/1.3 var(--font-sans); cursor: pointer; text-align: left;
    }
    #nav-current { display: flex; align-items: center; gap: var(--s2); }
    .nav-toggle .meta { margin-left: auto; font-weight: 400; }
    .sidebar nav { display: none; padding: 0 var(--s2) var(--s2); }
    .sidebar.open nav { display: block; }
    .nav-item { min-height: 44px; }
  }
  @media (max-width: 640px) {
    .topbar { position: static; padding: 0 var(--s3); gap: var(--s2); }
    .brand { gap: var(--s2); }
    .wide { display: none; }
    .narrow { display: inline; }
    .btn, .btn.sm { min-height: 44px; padding-inline: 10px; }
    .wizard-wrap, .shell { margin-top: var(--s3); padding: 0 var(--s3); }
    .shell { gap: var(--s3); }
    .card, .fold { margin-bottom: var(--s3); }
    .card, .wizard-card, .item-card, .wiz-card, .cand-card, .fold > summary { padding: var(--s4); }
    .fold-body { padding: 0 var(--s4) var(--s4); }
    .update { flex-wrap: wrap; align-items: flex-start; gap: var(--s3); padding: var(--s4); }
    .pair { display: grid; grid-template-columns: 1fr 1fr; width: 100%; }
    .pair > .full, .pair > .hidden + .btn:last-child, .dev-actions > .btn:last-child:nth-child(odd) { grid-column: 1 / -1; }
    /* Над парой стоит кнопка во всю ширину: последнюю кнопку растягивать не нужно. */
    .dev-actions > .full:first-child ~ .btn:last-child:nth-child(odd) { grid-column: auto; }
    .row.wrap { flex-wrap: wrap; }
    .row.wrap .grow { flex-basis: 100%; }
    .row.wrap .btn { width: 100%; }
    .wiz-footer { gap: var(--s2); }
    .stepper { grid-auto-rows: 1fr; }
    /* Область нажатия не меньше 44×44; отрицательные отступы сохраняют место галочки. */
    .step-pill { min-height: 44px; }
    summary.technical { padding-block: 13px; }
    .log-tools label { min-height: 44px; }
    .cand-hit { width: 44px; height: 44px; margin: -11px -12px -13px -13px; }
  }
  @media (max-width: 420px) { .brand-title { display: none; } }
  #help-status { color: var(--muted); font-size: 14px; margin: 8px 0 0; }
  #help-status:empty { margin: 0; }
  #sbp-settings > output:empty { display: none; }
  #help-topics { min-width: 0; overflow-wrap: anywhere; }
  /* Отступы стоят на заголовке, а не на карточке: нажатие по полям тоже раскрывает тему. */
  #help-topics > .card { --pad: var(--s5); padding: 0; }
  #help-topics summary { min-height: 44px; padding: var(--pad); border-radius: var(--r); cursor: pointer; font-size: 15px; font-weight: 600; }
  #help-topics summary:focus-visible { outline-offset: -2px; }
  #help-topics [open] > summary { padding-bottom: 12px; }
  #help-topics summary::marker { color: var(--link); }
  #help-topics :is(p, ul) { margin: 0 var(--pad) 12px; line-height: 1.6; }
  #help-topics .card > :last-child:not(summary) { margin-bottom: var(--pad); }
  @media (max-width: 640px) { #help-topics > .card { --pad: var(--s4); } }
  #help-topics ul { padding-left: 20px; }
  #help-topics li + li { margin-top: 8px; }
  #help-topics code { white-space: normal; }
</style>
</head>
<body>

<header class="topbar">
  <div class="brand">
    <div class="mark">KKM</div>
    <span class="brand-title">OpenKKM</span>
    <span id="ver-pill" class="badge">v0.9.8</span>
    <button class="btn tint hidden" id="top-update" onclick="topUpdateClick()">
      <svg viewBox="0 0 24 24" aria-hidden="true"><path d="M12 3v12M7 10l5 5 5-5M4 20h16"/></svg>
      <span class="wide" id="top-update-text">Проверить обновления</span><span class="narrow" id="top-update-short">Обновления</span>
    </button>
  </div>
  <button class="btn" id="theme-btn" onclick="toggleTheme()" title="Переключить светлую и тёмную тему">Тема</button>
</header>

<!-- ===================== ONBOARDING WIZARD (5 STEPS) ===================== -->
<div id="wizard-view" class="wizard-wrap hidden">
  <div class="wizard-card">
    <div class="stepper">
      <button class="step-pill" id="sp-1" onclick="goStep(1)">1. Драйверы</button>
      <button class="step-pill" id="sp-2" onclick="goStep(2)">2. Кассы и сеть</button>
      <button class="step-pill" id="sp-3" onclick="goStep(3)">3. Система</button>
      <button class="step-pill" id="sp-4" onclick="goStep(4)">4. Браузеры и HTTPS</button>
      <button class="step-pill" id="sp-5" onclick="goStep(5)">5. Проверка</button>
    </div>

    <div id="wstep-1">
      <h2 class="wiz-title">Шаг 1. Проверка драйверов</h2>
      <p class="wiz-lead" id="wiz-drv-lead">Проверяем, готов ли компьютер к подключению касс и банковских терминалов.</p>
      <div id="wiz-drivers-list" class="grid-list">Проверяем драйверы…</div>
      <div id="wiz-drv-recheck-row" class="hidden" style="margin-top:14px;">
        <button class="btn sm" onclick="loadWizardDrivers()">Проверить снова</button>
      </div>
      <div class="callout">
        <b>Другое оборудование.</b> Кассам Штрих-М и Дримкас отдельный драйвер не нужен. Для терминала Сбербанка нужна программа от банка (UPOS). Если поиск на следующем шаге их не найдёт, добавьте их после мастера на вкладке «Устройства».
      </div>
      <div id="wiz-conflicts-box" aria-live="polite"></div>
      <div class="wiz-footer">
        <button class="btn" onclick="closeWizard()">Пропустить мастер</button>
        <span id="wiz-conflicts-hint" class="meta hidden" style="flex:1">Проверьте предупреждения перед поиском оборудования.</span>
        <button class="btn primary" id="wiz-next-1" onclick="goStep(2)">Далее: поиск касс →</button>
      </div>
    </div>

    <div id="wstep-2" class="hidden">
      <h2 class="wiz-title">Шаг 2. Найденные кассы и терминалы</h2>
      <p class="wiz-lead">Оставьте галочки у своих устройств и дайте им понятные названия. С чужих терминалов из той же сети галочки снимите.</p>
      <div class="actions spaced">
        <button class="btn" id="wiz-scan-btn" onclick="scanWizardDevices()">Искать снова</button>
        <span id="wiz-scan-note" class="meta"></span>
      </div>
      <div id="wiz-step2-conflicts" aria-live="polite"></div>
      <div id="wiz-devices-list"></div>
      <div id="wiz-atol-missing-hint" class="callout warn hidden item-row">
        <div><b>Касса АТОЛ не нашлась?</b> На этом компьютере ещё нет 64-битного драйвера АТОЛ (ДТО 10).</div>
        <button class="btn sm" onclick="goStep(1)">← Установить на шаге 1</button>
      </div>
      <div class="callout">
        <b>Не нашёлся банковский терминал?</b> Проверьте, что он включён, подключён к этому компьютеру или к той же сети, а на экране написано «Ожидание команды от ККМ».
      </div>
      <div class="wiz-footer">
        <button class="btn" onclick="goStep(1)">← Назад</button>
        <button class="btn primary" id="wiz-next-2" onclick="applyWizardDevicesAndNext()">Сохранить выбранные →</button>
      </div>
    </div>

    <div id="wstep-3" class="hidden">
      <h2 class="wiz-title">Шаг 3. Автозапуск, обновления и отчёты об ошибках</h2>
      <p class="wiz-lead">Рекомендуем включить всё. Автозапуск и отчёты можно изменить позже на вкладке «Система».</p>

      <div class="rows">
        <label class="row">
          <span class="grow"><b>Автозапуск</b><span class="meta">OpenKKM включается сразу после входа в систему. Права администратора не нужны</span></span>
          <span class="switch"><input type="checkbox" id="wiz-autostart" /><span class="slider"></span></span>
        </label>
        <label class="row">
          <span class="grow"><b>Проверять обновления</b><span class="meta">OpenKKM сам узнаёт о новых версиях и показывает кнопку обновления вверху страницы</span></span>
          <span class="switch"><input type="checkbox" id="wiz-updater" /><span class="slider"></span></span>
        </label>
        <label class="row">
          <span class="grow"><b>Отправлять отчёты об ошибках</b><span class="meta">Помогает чинить сбои. Без ИНН, номеров карт, ФИО и чеков, если не включена расширенная диагностика</span></span>
          <span class="switch"><input type="checkbox" id="wiz-telemetry" /><span class="slider"></span></span>
        </label>
      </div>

      <div class="wiz-footer">
        <button class="btn" onclick="goStep(2)">← Назад</button>
        <button class="btn primary" onclick="applyWizardSystemAndNext()">Сохранить и продолжить →</button>
      </div>
    </div>

    <div id="wstep-4" class="hidden">
      <h2 class="wiz-title">Шаг 4. Браузеры и локальный HTTPS-сертификат</h2>
      <p class="wiz-lead">Нужен, если вы работаете с кассой через сайт в браузере. Если касса подключена к 1С или другой программе на этом компьютере, сразу нажмите «Далее».</p>
      <section class="wiz-card">
        <h3>Локальный HTTPS-сертификат</h3>
        <p>Без него браузер может блокировать связь сайта с кассой. Сертификат действует только на этом компьютере, права администратора не нужны.</p>
        <div id="wiz-tls-status" role="status">Проверяем сертификат…</div>
        <button class="btn ok" id="wiz-install-tls" disabled onclick="installTrustedHttps(true)">Установить HTTPS-сертификат</button>
        <p class="meta" id="wiz-tls-hint">Если Windows покажет окно «Предупреждение безопасности», нажмите «Да», чтобы доверять локальному сертификату OpenKKM на этом ПК.</p>
      </section>
      <section class="wiz-card">
        <h3>Расширение для браузера</h3>
        <p>Для Chrome, Яндекс Браузера, Edge и Firefox. Устанавливайте, если этого требует ваша веб-касса.</p>
        <div class="actions">
          <button class="btn" id="wiz-browser-install-btn" onclick="installBrowsersNow(true)">Установить расширение</button>
          <button class="btn" onclick="openExtFolder()">Открыть папку расширения</button>
        </div>
        <div id="wiz-browser-howto" class="callout ok hidden">
          <b>Файлы готовы, остался один шаг.</b> Откройте страницу расширений браузера, включите «Режим разработчика», нажмите «Загрузить распакованное расширение» и выберите папку <code>openkkm-extension</code>.
        </div>
        <div id="wiz-browsers-box" class="grid-list">Поиск установленных браузеров…</div>
      </section>
      <div class="wiz-footer">
        <button class="btn" onclick="goStep(3)">← Назад</button>
        <button class="btn primary" onclick="goStep(5)">Далее: проверка оборудования →</button>
      </div>
    </div>

    <div id="wstep-5" class="hidden">
      <h2 class="wiz-title">Шаг 5. Проверка оборудования</h2>
      <p class="wiz-lead">Убедитесь, что всё на связи. Проверка ничего не продаёт: X-отчёт не закрывает смену, а терминал не списывает деньги.</p>
      <div id="wiz-all-ok-banner" class="callout ok hidden">
        <b>Всё оборудование проверено и работает</b>
        <div>Можно завершить мастер и начинать работу.</div>
      </div>
      <div class="actions spaced">
        <button class="btn" id="wiz-check-all-btn" onclick="runWizardCheckAll()">Проверить всё сразу</button>
      </div>
      <div id="wiz-test-devices-list" class="grid-list">Загрузка списка устройств…</div>
      <details id="wiz-test-raw-wrap" class="hidden" style="margin-top:14px;">
        <summary class="technical">Подробности для поддержки</summary>
        <pre id="wiz-test-out" class="out"></pre>
      </details>
      <div class="wiz-footer">
        <button class="btn" onclick="goStep(4)">← Назад</button>
        <button class="btn primary" onclick="finishWizard()">Завершить и открыть настройки</button>
      </div>
    </div>
  </div>
</div>

<!-- ===================== MAIN SETTINGS WINDOW ===================== -->
<div id="settings-view" class="shell hidden">
  <section id="update-banner" class="update hidden" aria-label="Обновление программы">
    <svg class="up-ico" viewBox="0 0 24 24" aria-hidden="true"><path d="M12 3v12M7 10l5 5 5-5M4 20h16"/></svg>
    <div class="grow">
      <h3 id="update-banner-title"></h3>
      <p class="meta" id="update-banner-text"></p>
    </div>
    <div class="actions pair">
      <button class="btn primary" id="update-banner-apply" onclick="openUpdateCard(true)">Установить</button>
      <button class="btn" onclick="snoozeUpdate()">Позже</button>
    </div>
  </section>

  <aside class="sidebar" id="sidebar">
    <button class="nav-toggle" id="nav-toggle" aria-expanded="false" aria-controls="nav-list" onclick="toggleNav()">
      <span id="nav-current"><svg viewBox="0 0 24 24"><rect x="4" y="3" width="16" height="18" rx="2"/><path d="M8 7h8M8 11h8M8 15h5"/></svg> Устройства</span><span class="meta">Все разделы</span>
      <svg class="chev" viewBox="0 0 24 24" aria-hidden="true"><path d="M6 9l6 6 6-6"/></svg>
    </button>
    <nav id="nav-list" aria-label="Разделы">
    <button class="nav-item active" data-tab="devices" onclick="switchTab('devices', this)">
      <svg viewBox="0 0 24 24"><rect x="4" y="3" width="16" height="18" rx="2"/><path d="M8 7h8M8 11h8M8 15h5"/></svg>
      Устройства
    </button>
    <button class="nav-item" data-tab="diagnostics" onclick="switchTab('diagnostics', this)">
      <svg viewBox="0 0 24 24"><path d="M14.7 6.3a1 1 0 0 0 0 1.4l1.6 1.6a1 1 0 0 0 1.4 0l3.77-3.77a6 6 0 0 1-7.94 7.94l-6.91 6.91a2.12 2.12 0 0 1-3-3l6.91-6.91a6 6 0 0 1 7.94-7.94l-3.76 3.76z"/></svg>
      Диагностика и починка
    </button>
    <button class="nav-item" data-tab="drivers" onclick="switchTab('drivers', this)">
      <svg viewBox="0 0 24 24"><path d="M12 2v6M8 4v4M16 4v4M6 8h12v5a6 6 0 0 1-12 0V8zM12 19v3"/></svg>
      Драйверы
    </button>
    <button class="nav-item" data-tab="marking" onclick="switchTab('marking', this)">
      <svg viewBox="0 0 24 24"><rect x="3" y="3" width="7" height="7"/><rect x="14" y="3" width="7" height="7"/><rect x="3" y="14" width="7" height="7"/><path d="M14 14h3v3h-3zM19 19h2v2h-2zM19 14h2M14 19h2"/></svg>
      Честный ЗНАК
    </button>
    <button class="nav-item" data-tab="browsers" onclick="switchTab('browsers', this)">
      <svg viewBox="0 0 24 24"><circle cx="12" cy="12" r="9"/><path d="M3 12h18M12 3a14 14 0 0 1 0 18M12 3a14 14 0 0 0 0 18"/></svg>
      Браузеры
    </button>
    <button class="nav-item" data-tab="security" onclick="switchTab('security', this)">
      <svg viewBox="0 0 24 24"><path d="M12 3 4 6v6c0 4.5 3.4 8.3 8 9 4.6-.7 8-4.5 8-9V6z"/></svg>
      Безопасность и HTTPS
    </button>
    <button class="nav-item" data-tab="system" onclick="switchTab('system', this)">
      <svg viewBox="0 0 24 24"><circle cx="12" cy="12" r="3"/><path d="M19.4 15a1.6 1.6 0 0 0 .3 1.8l.1.1a2 2 0 1 1-2.8 2.8l-.1-.1a1.6 1.6 0 0 0-1.8-.3 1.6 1.6 0 0 0-1 1.5V21a2 2 0 1 1-4 0v-.1a1.6 1.6 0 0 0-1-1.5 1.6 1.6 0 0 0-1.8.3l-.1.1a2 2 0 1 1-2.8-2.8l.1-.1a1.6 1.6 0 0 0 .3-1.8 1.6 1.6 0 0 0-1.5-1H3a2 2 0 1 1 0-4h.1a1.6 1.6 0 0 0 1.5-1 1.6 1.6 0 0 0-.3-1.8l-.1-.1a2 2 0 1 1 2.8-2.8l.1.1a1.6 1.6 0 0 0 1.8.3H9a1.6 1.6 0 0 0 1-1.5V3a2 2 0 1 1 4 0v.1a1.6 1.6 0 0 0 1 1.5 1.6 1.6 0 0 0 1.8-.3l.1-.1a2 2 0 1 1 2.8 2.8l-.1.1a1.6 1.6 0 0 0-.3 1.8V9a1.6 1.6 0 0 0 1.5 1H21a2 2 0 1 1 0 4h-.1a1.6 1.6 0 0 0-1.5 1z"/></svg>
      Система
    </button>
    <button class="nav-item" data-tab="logs" onclick="switchTab('logs', this)">
      <svg viewBox="0 0 24 24"><path d="M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8z"/><polyline points="14 2 14 8 20 8"/><line x1="8" y1="13" x2="16" y2="13"/><line x1="8" y1="17" x2="13" y2="17"/></svg>
      Логи
    </button>
    <button class="nav-item" data-tab="tips" onclick="switchTab('tips', this)">
      <svg viewBox="0 0 24 24"><circle cx="12" cy="12" r="9"/><path d="M12 16v-4M12 8h.01"/></svg>
      Справка
    </button>
    <div class="nav-sep"></div>
    <button class="nav-item" onclick="openWizard(1)">
      <svg viewBox="0 0 24 24"><path d="M11 6h10M11 12h10M11 18h10M3 6l2 2 3-3M3 12l2 2 3-3M3 18l2 2 3-3"/></svg>
      Мастер настройки
    </button>
    <a class="nav-item" href="/swagger" target="_blank">
      <svg viewBox="0 0 24 24"><path d="M7 8l-4 4 4 4M17 8l4 4-4 4M14 4l-4 16"/></svg>
      Справочник API ↗
    </a>
    </nav>
  </aside>

  <section>
    <!-- TAB: DEVICES -->
    <div id="tab-devices" class="tab-pane active">
      <div id="port-conflict-banner"></div>
      <div id="alerts-box"></div>
      <div class="card">
        <div class="card-head">
          <div>
            <h2>Кассы и терминалы</h2>
            <p class="sub" id="devices-summary">Проверяем связь…</p>
          </div>
          <div class="actions pair">
            <button class="btn full" id="btn-discover" onclick="discoverNow()">Найти оборудование</button>
            <button class="btn" onclick="toggleAddDeviceForm()">Добавить вручную</button>
            <button class="btn" onclick="refreshAll()">Обновить список</button>
          </div>
        </div>
        <div id="add-device-form" class="item-card spaced hidden">
          <div class="item-title">Новое устройство</div>
          <div class="form-grid">
            <div class="field">
              <label for="new-dev-kind">Тип оборудования</label>
              <select id="new-dev-kind" onchange="onNewDevKindChange()">
                <option value="Atol5">Касса АТОЛ</option>
                <option value="ShtrihM">Касса Штрих-М / Ритейл-01Ф</option>
                <option value="DreamkasPirit">Касса Дримкас Вики Принт / Пирит</option>
                <option value="InpasSmartSale">Банковский терминал INPAS</option>
                <option value="SberbankPilot">Банковский терминал Сбербанк</option>
                <option value="Scale">Весы (Масса-К, Штрих-Принт)</option>
                <option value="BarcodeScanner">Сканер штрихкодов</option>
              </select>
            </div>
            <div class="field">
              <label for="new-dev-name">Название</label>
              <input type="text" id="new-dev-name" placeholder="Например: Касса 2 (зал)" />
            </div>
            <div class="field" id="new-dev-conn-field">
              <label for="new-dev-conn">Подключение</label>
              <input type="text" id="new-dev-conn" />
              <p class="meta" id="new-dev-conn-hint"></p>
            </div>
            <div class="field hidden" id="new-dev-scale-field">
              <label for="new-dev-scale">Модель весов</label>
              <select id="new-dev-scale">
                <option value="massa_k">Масса-К</option>
                <option value="shtrih_print">Штрих-Принт</option>
              </select>
            </div>
            <div class="field hidden" id="new-dev-extra-field">
              <label for="new-dev-extra">Путь к программе банка (pilot_nt.dll)</label>
              <input type="text" id="new-dev-extra" placeholder="C:\sc552\pilot_nt.dll" />
              <p class="meta">Можно не заполнять, если программа стоит в обычной папке.</p>
            </div>
          </div>
          <div class="actions">
            <button class="btn primary" onclick="addManualDevice()">Добавить устройство</button>
            <button class="btn" onclick="toggleAddDeviceForm()">Отмена</button>
          </div>
        </div>
        <div id="devices-list" class="grid-list">Загрузка…</div>
      </div>

      <details class="fold" id="specialist-fold">
        <summary>
          <div class="grow"><h3>Для специалистов</h3><p class="meta">Отправка команд кассе вручную</p></div>
          <svg class="chev" viewBox="0 0 24 24" aria-hidden="true"><path d="M6 9l6 6 6-6"/></svg>
        </summary>
        <div class="fold-body stack">
          <div class="alert-bar"><b>Команды выполняются на настоящей кассе</b>Оплата и чеки будут настоящими. Описание всех команд есть в <a href="/swagger" target="_blank">справочнике API</a>.</div>
          <div class="actions">
            <button class="btn sm" onclick="preset('List')">Список устройств</button>
            <button class="btn sm" onclick="preset('XReport')">X-отчёт</button>
            <button class="btn sm" onclick="preset('OfdReport')">Очередь ОФД</button>
            <button class="btn sm" onclick="preset('GetDataKKT')">Состояние кассы</button>
            <button class="btn sm" onclick="preset('PayCard')">Оплата картой</button>
            <button class="btn sm" onclick="preset('Marking')">Код маркировки</button>
          </div>
          <textarea id="cmd-json" class="code" aria-label="Команда в формате JSON" spellcheck="false">{
  "Command": "List"
}</textarea>
          <div class="actions">
            <button class="btn primary" onclick="execJson()">Выполнить</button>
            <span id="exec-meta" class="meta"></span>
          </div>
          <div id="cmd-pretty" class="hidden"></div>
          <pre id="cmd-out" class="out hidden"></pre>
        </div>
      </details>
    </div>

    <!-- TAB: DIAGNOSTICS -->
    <div id="tab-diagnostics" class="tab-pane">
      <div class="card">
        <div class="card-head">
          <div>
            <h2>Диагностика и починка</h2>
            <p class="sub">Находит программы и службы, которые мешают кассе или терминалу работать</p>
          </div>
          <div class="actions">
            <button class="btn warn" id="btn-diag-fix-all" disabled onclick="fixAllProblems()">Починить всё автоматически</button>
            <button class="btn" id="btn-diag-scan" onclick="loadDiagnosticsPanel()">Проверить снова</button>
            <button class="btn" id="btn-diag-archive" onclick="downloadDiagArchive(this)" title="ZIP для поддержки: версия, конфигурация без паролей и ключей, состояние устройств, обезличенные журналы">Собрать диагностический архив</button>
          </div>
        </div>
        <div id="diag-summary-box" class="spaced"></div>
        <div id="diag-last-result" class="spaced hidden"></div>
        <div id="diag-checks-list" class="grid-list">Нажмите «Проверить снова» для сканирования…</div>
      </div>
    </div>

    <!-- TAB: DRIVERS -->
    <div id="tab-drivers" class="tab-pane">
      <div class="card">
        <div class="card-head">
          <div>
            <h2>Драйверы оборудования</h2>
            <p class="sub">Что установлено на этом компьютере и где скачать недостающее</p>
          </div>
          <button class="btn" onclick="loadDriversPanel()">Проверить снова</button>
        </div>
        <div id="drivers-panel" class="grid-list">Загрузка…</div>
      </div>
      <details class="fold">
        <summary>
          <div class="grow"><h3>Порты USB и COM</h3><p class="meta">Что сейчас подключено к компьютеру</p></div>
          <svg class="chev" viewBox="0 0 24 24" aria-hidden="true"><path d="M6 9l6 6 6-6"/></svg>
        </summary>
        <div id="usb-ports-panel" class="fold-body meta">Загрузка…</div>
      </details>
    </div>

    <!-- TAB: MARKING / PERMIT REGIM -->
    <div id="tab-marking" class="tab-pane">
      <div class="card stack">
        <div>
          <h2>Честный ЗНАК</h2>
          <p class="sub">Разрешительный режим: код маркировки проверяется до продажи товара</p>
        </div>
        <div class="rows">
          <label class="row">
            <span class="grow"><b>Проверять коды маркировки перед продажей</b><span class="meta">Включите, если продаёте маркированные товары. OpenKKM сам проверит код и добавит результат в чек</span></span>
            <span class="switch"><input type="checkbox" id="pr-enabled" onchange="togglePermitRegim()" /><span class="slider"></span></span>
          </label>
        </div>
        <div id="marking-fields" class="stack hidden">
          <div class="field">
            <label for="pr-key">Ключ X-API-KEY из личного кабинета Честного ЗНАКа</label>
            <input type="password" id="pr-key" autocomplete="off" placeholder="Вставьте ключ" />
          </div>
          <div class="rows">
            <label class="row">
              <span class="grow"><b>Проверять без интернета</b><span class="meta">Если интернет пропал или отвечает медленно, код проверит локальный модуль (ЛМ ЧЗ) на этом компьютере</span></span>
              <span class="switch"><input type="checkbox" id="pr-lmchz-en" checked onchange="syncPermitUi()" /><span class="slider"></span></span>
            </label>
          </div>
          <div id="lmchz-fields" class="stack">
            <div class="form-grid">
              <div class="field">
                <label for="pr-lmchz-url">Адрес локального модуля</label>
                <input type="text" id="pr-lmchz-url" placeholder="http://127.0.0.1:5995" />
              </div>
              <div class="field">
                <label for="pr-lmchz-user">Логин и пароль локального модуля</label>
                <div class="actions">
                  <input type="text" id="pr-lmchz-user" placeholder="Логин" />
                  <input type="password" id="pr-lmchz-pass" aria-label="Пароль локального модуля" autocomplete="off" placeholder="Пароль" />
                </div>
              </div>
            </div>
            <div class="actions">
              <button class="btn" onclick="initLmChzNow()">Инициализировать ЛМ ЧЗ</button>
              <span class="meta">Нужно один раз, после установки локального модуля</span>
            </div>
          </div>
          <details>
            <summary class="technical">Редкие настройки</summary>
            <div class="stack" style="margin-top:12px;">
              <div class="field">
                <label for="pr-lm">Адрес шлюза ТС ПИоТ (если используется)</label>
                <input type="text" id="pr-lm" placeholder="https://localhost:51401" />
              </div>
              <div class="rows">
                <label class="row">
                  <span class="grow"><b>Тестовый режим</b><span class="meta">Коды проверяются на учебном сервере Честного ЗНАКа. Для настоящих продаж выключите</span></span>
                  <span class="switch"><input type="checkbox" id="pr-sandbox" /><span class="slider"></span></span>
                </label>
              </div>
            </div>
          </details>
          <div class="actions">
            <button class="btn primary" onclick="savePermitRegim()">Сохранить</button>
            <span class="meta">Применяется сразу, без перезапуска</span>
          </div>
        </div>
      </div>
    </div>

    <!-- TAB: BROWSERS -->
    <div id="tab-browsers" class="tab-pane">
      <div class="card">
        <div class="card-head">
          <div>
            <h2>Расширение для браузера</h2>
            <p class="sub">Связывает веб-кассу с оборудованием в Chrome, Яндекс Браузере, Edge и Firefox. Права администратора не нужны</p>
          </div>
          <div class="actions">
            <button class="btn primary" onclick="installBrowsersNow(false)">Установить расширение</button>
            <button class="btn" onclick="openExtFolder()">Открыть папку расширения</button>
          </div>
        </div>
        <div id="browsers-panel" class="grid-list">Загрузка…</div>
      </div>
    </div>

    <!-- TAB: SECURITY & HTTPS -->
    <div id="tab-security" class="tab-pane">
      <div class="card">
        <div class="card-head">
          <div>
            <h2>Безопасность и HTTPS</h2>
            <p class="sub">Сертификат нужен, если вы работаете с кассой через сайт: без него браузер может блокировать связь</p>
          </div>
        </div>
        <div class="item-card">
          <div class="item-row">
            <div>
              <div class="item-title">
                <span>Сертификат для https://localhost:<span id="tls-port-label">5894</span></span>
                <span id="tls-badge" class="badge hidden"></span>
              </div>
              <div id="tls-status-text" class="meta">Проверяем сертификат…</div>
            </div>
            <button class="btn ok" id="btn-install-tls" onclick="installTrustedHttps()">Установить HTTPS-сертификат</button>
          </div>
        </div>
      </div>

      <details class="fold">
        <summary>
          <div class="grow"><h3>Пароль и доступ для сайтов</h3><p class="meta">Кто может отправлять команды кассе. Обычно менять не нужно</p></div>
          <svg class="chev" viewBox="0 0 24 24" aria-hidden="true"><path d="M6 9l6 6 6-6"/></svg>
        </summary>
        <div class="fold-body stack">
          <div class="form-grid">
            <div class="field">
              <label for="sec-user">Логин (Basic Auth)</label>
              <input type="text" id="sec-user" autocomplete="off" placeholder="Не задан" />
              <p class="meta">Если логин пуст, пароль не спрашивается.</p>
            </div>
            <div class="field">
              <label for="sec-pass">Пароль</label>
              <input type="password" id="sec-pass" autocomplete="new-password" placeholder="Не задан" />
              <p class="meta">Точки означают сохранённый пароль: не трогайте поле, чтобы его не менять.</p>
            </div>
          </div>
          <div class="form-grid">
            <div class="field">
              <label for="sec-origins">Разрешённые сайты (CORS), по одному в строке</label>
              <textarea id="sec-origins" placeholder="https://pos.example.ru&#10;https://crm.example.ru"></textarea>
              <p class="meta">Если список пуст, команды кассе может отправлять любой сайт, открытый на этом компьютере.</p>
            </div>
            <div class="field">
              <label for="sec-https-port">Порт HTTPS</label>
              <input type="number" id="sec-https-port" placeholder="5894" />
              <p class="meta">Обычно 5894. Если поле пустое, HTTPS выключен.</p>
            </div>
          </div>
          <div class="actions">
            <button class="btn primary" onclick="saveSecurity()">Сохранить</button>
            <span class="meta">Применяется сразу, без перезапуска</span>
          </div>
        </div>
      </details>
    </div>

    <!-- TAB: SYSTEM -->
    <div id="tab-system" class="tab-pane">
      <section class="card stack">
        <h2>Основные параметры</h2>
        <div class="rows">
          <label class="row">
            <span class="grow"><b>Автозапуск</b><span class="meta" id="sys-autostart-desc">OpenKKM включается сразу после входа в систему</span></span>
            <span class="switch"><input type="checkbox" id="sys-autostart" onchange="toggleAutostart(this.checked)" /><span class="slider"></span></span>
          </label>
          <div class="alert-bar error row-note hidden" id="sys-autostart-broken" role="alert">
            <b>Автозапуск сломан: не найден файл</b>
            <code id="sys-autostart-path"></code>
            OpenKKM не включится сам, и касса не сможет пробить чек, пока программу не откроют.
            <div class="actions pair"><button class="btn primary full" id="btn-autostart-fix" onclick="fixAutostart()">Исправить</button></div>
          </div>
          <div class="alert-bar row-note hidden" id="sys-autostart-windows" role="note">
            <b>Автозапуск отключён в Windows</b>
            Включить его можно только там:
            <ol class="alert-steps">
              <li>Откройте Диспетчер задач: Ctrl + Shift + Esc.</li>
              <li>Перейдите в раздел «Автозагрузка».</li>
              <li>Выберите OpenKKM и нажмите «Включить».</li>
            </ol>
            <div class="actions pair"><button class="btn full" id="btn-autostart-recheck" onclick="recheckAutostart()">Проверить снова</button></div>
          </div>
          <div class="row wrap">
            <span class="grow"><b>Ярлык на рабочем столе</b><span class="meta" id="sys-shortcuts-desc">Открывает эту панель настроек</span></span>
            <button class="btn" id="btn-create-shortcut" onclick="createShortcutsNow()">Создать ярлык</button>
          </div>
          <label class="row">
            <span class="grow"><b>Отправлять отчёты об ошибках</b><span class="meta" id="sys-telemetry-desc">Без ИНН, номеров карт, ФИО и чеков</span></span>
            <span class="switch"><input type="checkbox" id="sys-telemetry" onchange="toggleTelemetry(this.checked)" /><span class="slider"></span></span>
          </label>
        </div>
      </section>

      <section class="card stack" id="update-card" aria-label="Обновление программы">
        <div class="title">
          <svg class="up-ico" viewBox="0 0 24 24" aria-hidden="true"><path d="M12 3v12M7 10l5 5 5-5M4 20h16"/></svg>
          <div class="grow">
            <h2 id="sys-update-title">Обновление OpenKKM</h2>
            <p class="sub" id="sys-update-text">Узнаём состояние…</p>
          </div>
        </div>
        <div class="alert-bar hidden" id="sys-update-notice" role="note"><b id="sys-update-notice-title"></b><span id="sys-update-notice-text"></span></div>
        <div class="alert-bar hidden" id="sys-update-blocked" role="note"></div>
        <div class="hidden" id="sys-update-progress" role="status"></div>
        <div class="actions pair">
          <button class="btn primary hidden" id="btn-apply-update" onclick="installUpdate()">Установить сейчас</button>
          <button class="btn primary" id="btn-check-update" onclick="checkUpdates()">Проверить обновления</button>
        </div>
        <div class="rows">
          <label class="row">
            <span class="grow"><b>Устанавливать обновления автоматически</b><span class="meta">Проверка каждые 6 часов</span></span>
            <span class="switch"><input type="checkbox" id="sys-upd-auto" onchange="saveUpdaterPolicy()" /><span class="slider"></span></span>
          </label>
          <label class="row">
            <span class="grow"><b>Только при закрытой смене</b><span class="meta">Чтобы не прерывать работу кассира</span></span>
            <span class="switch"><input type="checkbox" id="sys-upd-shift" checked onchange="saveUpdaterPolicy()" /><span class="slider"></span></span>
          </label>
        </div>
      </section>

      <h2 class="group">Дополнительные функции</h2>

      <details class="fold" id="sbp-card">
        <summary>
          <div class="grow"><h3>Прямой СБП</h3><p class="meta">Оплата по QR-коду без банковского терминала</p></div>
          <span class="badge" id="sbp-badge">Выключено</span>
          <svg class="chev" viewBox="0 0 24 24" aria-hidden="true"><path d="M6 9l6 6 6-6"/></svg>
        </summary>
        <form class="fold-body stack" id="sbp-settings" onsubmit="saveSbp(event)">
          <div class="rows">
            <label class="row">
              <span class="grow"><b>Принимать оплату по СБП</b><span class="meta">Покупатель сканирует QR-код, деньги приходят на ваш счёт в банке</span></span>
              <span class="switch"><input type="checkbox" name="enabled" id="sbp-enabled" onchange="toggleSbp(this)" /><span class="slider"></span></span>
            </label>
          </div>
          <div id="sbp-fields" class="stack hidden">
            <div class="form-grid">
              <label>Банк<select name="provider"><option value="Emulator">Учебный режим (без денег)</option><option value="Raiffeisen">Райффайзенбанк</option><option value="Tochka">Точка Банк</option></select></label>
              <label>Идентификатор продавца<input name="merchant_id"></label>
              <label>Счёт и БИК (только Точка Банк)<input name="account_id" placeholder="40702…/044525104"></label>
              <label>Токен банка<input name="secret_token" type="password" autocomplete="new-password" placeholder="Оставьте пустым, чтобы не менять"></label>
            </div>
            <div class="rows">
              <label class="row">
                <span class="grow"><b>Печатать QR-код на чековой ленте</b><span class="meta">Если экрана покупателя нет</span></span>
                <span class="switch"><input name="auto_print_qr" type="checkbox" /><span class="slider"></span></span>
              </label>
            </div>
            <details id="sbp-rare">
              <summary class="technical">Редкие настройки</summary>
              <div class="stack" style="margin-top:12px;">
                <div class="form-grid">
                  <label>Срок действия QR-кода, секунд<input required type="number" min="60" max="3600" name="qr_ttl_secs" oninvalid="document.getElementById('sbp-rare').open=true"></label>
                  <label>Как часто спрашивать банк, миллисекунд<input required type="number" min="500" max="10000" name="poll_interval_ms" oninvalid="document.getElementById('sbp-rare').open=true"></label>
                  <label>Адрес банка для испытаний<input type="url" name="api_base_url" placeholder="По умолчанию" oninvalid="document.getElementById('sbp-rare').open=true"></label>
                </div>
                <div class="rows">
                  <label class="row">
                    <span class="grow"><b>Разрешить адрес без шифрования (http)</b><span class="meta">Только для испытаний на этом компьютере</span></span>
                    <span class="switch"><input name="allow_insecure_http" type="checkbox" /><span class="slider"></span></span>
                  </label>
                </div>
              </div>
            </details>
            <p class="meta">При смене банка или адреса введите токен заново. В учебном режиме настоящие платежи не принимаются.</p>
            <div class="actions">
              <button class="btn primary" type="submit">Сохранить</button>
              <a class="btn" href="/sbp-display" target="_blank" rel="noopener">Открыть экран покупателя ↗</a>
            </div>
          </div>
          <output class="meta"></output>
        </form>
      </details>

      <details class="fold" id="fleet-card">
        <summary>
          <div class="grow"><h3>Мониторинг парка</h3><p class="meta">Состояние касс этой точки на сервере вашей сети</p></div>
          <span class="badge" id="fleet-badge">Выключено</span>
          <svg class="chev" viewBox="0 0 24 24" aria-hidden="true"><path d="M6 9l6 6 6-6"/></svg>
        </summary>
        <div class="fold-body stack">
        <div class="rows">
          <label class="row">
            <span class="grow"><b>Отправлять состояние на сервер парка</b><span class="meta">Чеки, суммы, ИНН и ФИО не передаются</span></span>
            <span class="switch"><input type="checkbox" id="fleet-enabled" onchange="toggleFleet(this)" /><span class="slider"></span></span>
          </label>
        </div>
        <div id="fleet-fields" class="stack hidden">
        <div class="item-card">
          <div id="fleet-status" class="meta" role="status">Загрузка…</div>
          <div id="fleet-test-result" class="meta hidden" role="status"></div>
        </div>
        <div class="form-grid">
          <div class="field">
            <label for="fleet-server-url">Адрес сервера парка</label>
            <input type="text" id="fleet-server-url" placeholder="https://fleet.example.ru" autocomplete="off" oninput="fleetServerChanged()" />
          </div>
          <div class="field">
            <label for="fleet-point-id">Идентификатор точки</label>
            <input type="text" id="fleet-point-id" placeholder="msk-001" autocomplete="off" />
          </div>
        </div>
        <div class="form-grid">
          <div class="field">
            <label for="fleet-token">Токен точки (выдаёт администратор сети)</label>
            <input type="password" id="fleet-token" placeholder="Не задан" autocomplete="new-password" />
            <p class="meta hidden" id="fleet-token-hint" style="color:var(--warn)">Адрес сервера изменён — введите токен точки заново: сохранённый токен на другой сервер не отправляется.</p>
          </div>
          <div class="field">
            <label for="fleet-interval">Как часто отправлять, секунд (60–3600)</label>
            <input type="number" id="fleet-interval" min="60" max="3600" step="1" placeholder="300" />
          </div>
        </div>
        <div class="rows">
          <label class="row">
            <span class="grow"><b>Обновляться только в часы, заданные сетью</b><span class="meta">Окно автоматической установки обновлений задаёт сервер парка</span></span>
            <span class="switch"><input type="checkbox" id="fleet-respect-window" checked /><span class="slider"></span></span>
          </label>
          <label class="row">
            <span class="grow"><b>Передавать заводской номер кассы</b><span class="meta">Если выключено, сервер парка видит только условное имя</span></span>
            <span class="switch"><input type="checkbox" id="fleet-send-serial" /><span class="slider"></span></span>
          </label>
          <label class="row">
            <span class="grow"><b>Разрешить адрес без шифрования (http)</b><span class="meta">Только для испытаний в закрытой сети</span></span>
            <span class="switch"><input type="checkbox" id="fleet-insecure" /><span class="slider"></span></span>
          </label>
        </div>
        <div class="actions">
          <button class="btn primary" id="btn-fleet-save" onclick="saveFleet()">Сохранить</button>
          <button class="btn" id="btn-fleet-test" onclick="testFleet()">Проверить связь</button>
          <span class="meta">Применяется сразу, без перезапуска</span>
        </div>
        </div>
        </div>
      </details>

      <details class="fold" id="diag-card">
        <summary>
          <div class="grow"><h3>Расширенная диагностика</h3><p class="meta">Подробные журналы для поддержки, только для своих касс</p></div>
          <span class="badge" id="verbose-badge">Выключено</span>
          <svg class="chev" viewBox="0 0 24 24" aria-hidden="true"><path d="M6 9l6 6 6-6"/></svg>
        </summary>
        <div class="fold-body stack">
          <div class="rows">
            <label class="row">
              <span class="grow"><b>Передавать подробные журналы</b><span class="meta">Отправляет полные ответы касс и терминалов, слипы и реквизиты чеков. Номера банковских карт скрыты</span></span>
              <span class="switch"><input type="checkbox" id="sys-telemetry-verbose" onchange="saveDiagnostics()" /><span class="slider"></span></span>
            </label>
          </div>
          <div id="verbose-fields" class="stack hidden">
            <div class="alert-bar hidden" id="sys-diag-note"><b>Журналы сейчас не отправляются</b>Включите «Отправлять отчёты об ошибках» в «Основных параметрах».</div>
            <div class="field">
              <label for="sys-telemetry-label">Метка кассы</label>
              <input id="sys-telemetry-label" type="text" maxlength="120" placeholder="Например: Тверь, Центральный рынок" />
              <p class="meta">По метке поддержка найдёт вашу кассу. Если поле пустое, передаётся имя компьютера.</p>
            </div>
            <div class="actions">
              <button class="btn primary" id="sys-telemetry-save" onclick="saveDiagnostics()">Сохранить метку</button>
              <button class="btn" id="sys-telemetry-now" disabled onclick="sendDiagnostics(this)">Отправить снимок сейчас</button>
            </div>
          </div>
        </div>
      </details>

      <p class="meta">Разработчик и поддержка: <a href="https://mtkv.ru" target="_blank" rel="noopener">mtkv.ru</a> · <a href="mailto:d@mtkv.ru">d@mtkv.ru</a> · <a href="https://github.com/matacoder/openkkm" target="_blank" rel="noopener">GitHub</a></p>
    </div>

    <!-- TAB: LOGS -->
    <div id="tab-logs" class="tab-pane">
      <div class="card">
        <div class="card-head">
          <div>
            <h2>Логи</h2>
            <p class="sub">Чеки, смены, оплаты и ошибки по дням. Хранятся последние 30 файлов</p>
          </div>
          <div class="actions">
            <button class="btn primary" id="btn-log-diag-archive" onclick="downloadDiagArchive(this)" title="ZIP для поддержки с обезличенными журналами">Собрать диагностический архив</button>
            <button class="btn" id="btn-log-download" onclick="downloadActiveLog()">Скачать .log</button>
            <button class="btn" onclick="openLogsFolder()">Папка логов</button>
            <button class="btn" onclick="loadLogsPanel()">Обновить</button>
          </div>
        </div>
        <div class="actions">
          <select id="log-file-select" aria-label="День журнала" onchange="loadLogsPanel()"></select>
          <div class="actions" id="log-filter-pills">
            <button class="btn sm primary" data-flt="all" onclick="setLogFilter('all', this)">Все</button>
            <button class="btn sm" data-flt="check" onclick="setLogFilter('check', this)">Чеки</button>
            <button class="btn sm" data-flt="shift" onclick="setLogFilter('shift', this)">Смены и отчёты</button>
            <button class="btn sm" data-flt="card" onclick="setLogFilter('card', this)">Оплаты</button>
            <button class="btn sm" data-flt="error" onclick="setLogFilter('error', this)">Ошибки</button>
            <button class="btn sm" data-flt="system" onclick="setLogFilter('system', this)">Система</button>
          </div>
        </div>
        <div class="log-tools">
          <input type="search" id="log-search" placeholder="Поиск: событие, устройство, номер операции…" aria-label="Поиск по записям журнала" oninput="renderLogs(true)">
          <label><span class="meta">Исходный текст</span><span class="switch"><input id="log-raw" type="checkbox" role="switch" onchange="renderLogs()"><span class="slider"></span></span></label>
        </div>
        <div id="log-dir-meta" class="meta"></div>
        <div id="log-lines-box">Загрузка журнала…</div>
        <button class="btn sm" hidden id="log-more" onclick="logCount+=100;renderLogs()">Показать ещё</button>
      </div>
    </div>

    <!-- TAB: TIPS -->
    <div id="tab-tips" class="tab-pane">
      <div class="card">
        <div class="card-head">
          <div>
            <h2>Справка OpenKKM</h2>
            <p class="sub">Выберите тему или введите часть сообщения об ошибке.</p>
          </div>
          <div class="help-actions">
            <button class="btn sm" onclick="switchTab('diagnostics')">Диагностика и починка</button>
            <button class="btn sm" onclick="switchTab('drivers')">Драйверы</button>
            <button class="btn sm" onclick="switchTab('logs')">Логи</button>
          </div>
        </div>
        <input type="search" placeholder="Поиск по справке (например: ОФД, DualConnector, смена, HTTPS)…" id="help-search" aria-label="Поиск по справке" aria-controls="help-topics">
        <p id="help-status" role="status"></p>
      </div>
      <div id="help-topics">
        <details class="card" open>
          <summary>Быстрый старт и установка</summary>
          <p><strong>Первый запуск.</strong> Скачайте <a href="https://github.com/matacoder/openkkm/releases/latest" target="_blank" rel="noopener">последний выпуск OpenKKM</a> для Windows и запустите установщик под учётной записью кассира. Программа устанавливается в <code>%LOCALAPPDATA%\OpenKKM</code>. Чтобы открыть папку, нажмите <strong>Win + R</strong>, вставьте путь и нажмите <strong>Enter</strong>.</p>
          <p><strong>Перед первой продажей.</strong> В мастере включите автозапуск при входе в Windows. Для этого права администратора не нужны. Включите кассу и терминал, подключите их к компьютеру или сети. На вкладке «Устройства» нажмите «Обновить список». Проверьте модель и номер каждого устройства. Если нужного устройства нет, выберите «Добавить вручную».</p>
          <p><strong>Как вернуться к настройкам?</strong> Откройте ярлык OpenKKM на рабочем столе или в меню «Пуск». Повторный запуск открывает настройки уже работающей программы. Текущая смена остаётся открытой.</p>
        </details>
        <details class="card">
          <summary>Кассы АТОЛ 5.x (ФФД 1.2)</summary>
          <p><strong>Подключение по USB.</strong> Установите <a href="https://fs.atol.ru/SitePages/%D0%A6%D0%B5%D0%BD%D1%82%D1%80%20%D0%B7%D0%B0%D0%B3%D1%80%D1%83%D0%B7%D0%BA%D0%B8.aspx?raz1=%D0%9F%D1%80%D0%BE%D0%B3%D1%80%D0%B0%D0%BC%D0%BC%D0%BD%D0%BE%D0%B5%20%D0%BE%D0%B1%D0%B5%D1%81%D0%BF%D0%B5%D1%87%D0%B5%D0%BD%D0%B8%D0%B5&amp;raz2=%D0%94%D0%A2%D0%9E&amp;raz3=10.x" target="_blank" rel="noopener">драйвер АТОЛ ДТО 10 x64</a>. Закройте тестовую утилиту драйвера, чтобы она освободила порт. На вкладке «Драйверы» проверьте, что OpenKKM видит ДТО. При ручном добавлении кассы АТОЛ оставьте поле «Подключение» пустым. Так включится режим <code>USB Auto</code>. На вкладке «Устройства» нажмите «Состояние» и сверьте данные кассы и фискального накопителя (ФН). Подробности подключения есть в <a href="https://integration.atol.ru/" target="_blank" rel="noopener">документации АТОЛ</a>.</p>
          <p><strong>«Неотправленных документов: 1»</strong> означает, что один документ ещё ждёт подтверждения от оператора фискальных данных (ОФД). Сразу после продажи это возможно. Не пробивайте чек повторно. В карточке кассы нажмите «Ещё», затем «Очередь ОФД», и через несколько минут проверьте счётчик ещё раз.</p>
          <p><strong>Очередь растёт.</strong> Проверьте интернет на кассовом компьютере. Если касса передаёт данные через USB, откройте <code>services.msc</code> и проверьте, работает ли служба АТОЛ Ethernet over USB (EoU). После восстановления связи убедитесь, что очередь уменьшается. Если число не меняется, сообщите администратору время первого неотправленного документа и результат проверки ОФД.</p>
          <p><strong>Смена открыта больше 24 часов.</strong> Если касса отклоняет продажу, проверьте время открытия через «Состояние». Убедитесь, что нет незавершённых оплат и открытого чека. Закройте смену, дождитесь отчёта о закрытии и откройте новую смену в кассовой программе. X-отчёт смену не закрывает.</p>
        </details>
        <details class="card">
          <summary>Банковские терминалы INPAS / PAX</summary>
          <p><strong>Какой режим выбрать?</strong> Уточните у банка, как подключён терминал. В разделе «Устройства» выберите «Добавить вручную» и «Банковский терминал INPAS». Для одного терминала используйте один режим.</p>
          <ul>
            <li><strong>USB с хост-прокси банка.</strong> Если терминал выходит в банк через компьютер, установите <a href="https://cloud.inpas.ru/index.php/s/Z466fTKq5rXYLNR" target="_blank" rel="noopener">DualConnector и USB-драйверы PAX</a>. Оставьте поле подключения пустым для автоматического выбора <code>DualConnector.dll</code>. Администратор должен сверить сертификат издателя с банком и записать его отпечаток (40 шестнадцатеричных знаков без пробелов) в системную переменную Windows OPENKKM_INPAS_SIGNER. Допускается только подписанная библиотека в папке INPAS\DualConnector внутри Program Files или Program Files (x86) с правами записи только у администраторов и системных служб. При смене сертификата проверьте его заново. Для переключения с COM укажите TerminalID действующего терминала. Служба DualConnector должна работать, она управляет портом терминала.</li>
            <li><strong>DualConnector 2.0 по HTTP.</strong> Если банк настроил локальный HTTP-сервис, укажите <code>http://127.0.0.1:9015</code> или адрес из его настроек. Убедитесь, что сервис запущен на указанном компьютере.</li>
            <li><strong>Прямое подключение по Ethernet (LAN).</strong> Если терминал принимает команды по сети, укажите его IP-адрес и порт, например <code>192.168.1.50:5555</code>. Возьмите фактические значения из настроек терминала.</li>
          </ul>
          <p><strong>Проверка связи.</strong> Дождитесь сообщения «Ожидание команды от ККМ» и нажмите «Проверить связь» в карточке терминала. Если не хватает компонентов, проверьте <a href="https://www.inpas.ru/software/dopolnitelnoe-po/" target="_blank" rel="noopener">дополнительное ПО INPAS</a>.</p>
          <p><strong>Перезапуск связи с терминалом (Windows).</strong> Если терминал перестал отвечать, нажмите в его карточке «Перезапустить связь с терминалом». Пока терминал на связи, эта кнопка спрятана под «Ещё». Во время оплаты (на этом терминале или на другом терминале той же службы DualConnector) OpenKKM откажет и ничего не перезапустит. Окно UAC нужно подтвердить в течение 2 минут — позже сценарий ничего не делает. На время перезапуска службы приостанавливаются все терминалы, работающие через неё на этом компьютере, а изменение и удаление устройств недоступно. OpenKKM закроет своё соединение с терминалом и одним запросом прав администратора (окно UAC — нажмите «Да») перезапустит службу «Dual Connector Service» (если терминал работает через DualConnector на этом компьютере) и USB-устройство COM-порта терминала. Компьютер не перезагружается, встроенные порты не трогаются, признак обязательной сверки сохраняется. Затем OpenKKM проверит связь и покажет результат каждого шага, а если связь не восстановилась — порядок действий вручную.</p>
          <p><strong>Оплата по СБП.</strong> Если банк подключил СБП, выберите этот способ в кассовой программе. Покупатель сканирует QR-код. Дождитесь подтверждения оплаты на кассе. При потере связи сначала проверьте результат операции у банка, чтобы не списать деньги дважды.</p>
          <p><strong>Сверка итогов.</strong> В конце дня завершите все оплаты. В карточке кассы нажмите «Закрыть смену». OpenKKM закроет кассовую смену и запустит сверку итогов на терминале. Проверьте отдельно отчёт кассы и результат сверки терминала. При расхождении сохраните оба отчёта для администратора.</p>
        </details>
        <details class="card">
          <summary>Другое оборудование</summary>
          <p>В разделе «Устройства» нажмите «Добавить вручную», выберите тип оборудования и укажите параметры подключения. После сохранения проверьте устройство в его карточке.</p>
          <ul>
            <li><strong>Штрих-М / Ритейл-01Ф.</strong> Для последовательного подключения укажите COM-порт из диспетчера устройств Windows, для TCP — адрес кассы и порт. Нажмите «Состояние».</li>
            <li><strong>Сбербанк.</strong> Установите комплект UPOS от банка с библиотекой <code>pilot_nt.dll</code>. Выберите «Банковский терминал Сбербанк» и нажмите «Проверить связь».</li>
            <li><strong>Весы.</strong> Выберите COM-порт весов, освободите платформу и проверьте ноль. Положите товар, нажмите «Взвесить» и сравните результат с дисплеем.</li>
            <li><strong>Сканер штрихкодов (ШК).</strong> Для сканера в режиме COM нажмите «Считать штрихкод» и отсканируйте этикетку. Если цифры попадают прямо в текстовое поле, проверьте режим клавиатуры в настройках сканера. Веб-касса может получать события сканирования через поток SSE по адресу <code>GET /api/events/stream</code>.</li>
          </ul>
        </details>
        <details class="card">
          <summary>Честный ЗНАК · Разрешительный режим и ЛМ ЧЗ</summary>
          <p><strong>Настройка.</strong> На вкладке «Честный ЗНАК» включите «Проверять коды маркировки перед продажей» и укажите ключ <code>X-API-KEY</code>. Если используется шлюз ТС ПИоТ, его адрес задаётся в «Редких настройках». Для работы без интернета установите <a href="https://xn--80ajghhoc2aj1c8b.xn--p1ai/local-module/" target="_blank" rel="noopener">локальный модуль Честного ЗНАКа</a>, включите «Проверять без интернета» и укажите адрес <code>http://localhost:5995</code> и учётные данные модуля. Сохраните настройки.</p>
          <p><strong>Как проходит проверка?</strong> Отсканируйте Data Matrix с упаковки. Порядок проверки — CDN → ТС ПИоТ → ЛМ ЧЗ. Сначала OpenKKM обращается к узлам Честного ЗНАКа, затем при недоступности — к настроенному шлюзу. Если онлайн-ответа нет, используется включённый локальный модуль. Явный запрет продажи завершает проверку.</p>
          <p><strong>Если код не прошёл проверку.</strong> Сверьте товар и упаковку. Если код не читается, расправьте этикетку и повторите сканирование. При запрете отложите товар и передайте причину администратору. При ошибке связи проверьте доступность модуля на вкладке «Драйверы».</p>
          <p><strong>Возврат маркированного товара.</strong> Найдите исходную продажу, выберите «Возврат прихода» в кассовой программе и считайте код с возвращаемой упаковки. При возврате сам по себе статус «уже продан» не мешает проверке. Заблокированный код по-прежнему не пройдёт. Сверьте позицию и сумму до подтверждения. Если код повреждён, обратитесь к администратору. Не подставляйте код другой упаковки.</p>
        </details>
        <details class="card">
          <summary>Требования к кассам в 2027 году</summary>
          <p>Сроки указаны по предварительным данным и ждут сверки с текстами приказов. Актуальный список — на странице <a href="https://openkkm.ru/roadmap" target="_blank" rel="noopener">openkkm.ru/roadmap</a>.</p>
          <p><strong>Почему в «Устройствах» появилось предупреждение со сроком?</strong> OpenKKM читает у кассы на связи прошивку и версию ФФД и заранее показывает, что нужно сделать и к какой дате. Выполните шаги из предупреждения и нажмите «Состояние» в карточке кассы. У касс Штрих-М версия ФФД автоматически не определяется — уточните её в сервисном центре.</p>
          <p><strong>«Чек не пробит… пока не поддерживает…»</strong> Чеки с АУСН, дистанционной продажей маркированного товара и продажей цифровой валюты реальные кассы пока не принимают. OpenKKM отклоняет такой чек до оплаты на терминале и ничего не меняет в нём сам. Пробейте чек на кассе, которая поддерживает этот реквизит, или исправьте его в учётной системе, если он указан по ошибке.</p>
          <p><strong>Цифровой рубль и цифровая валюта — не одно и то же.</strong> Оплату цифровыми рублями выбирайте как способ оплаты. Продажа цифровой валюты — это предмет расчёта в строке чека.</p>
        </details>
        <details class="card">
          <summary>HTTPS, браузеры и безопасность</summary>
          <p><strong>Браузер предупреждает о сертификате.</strong> На кассовом компьютере откройте «Безопасность и HTTPS» и нажмите «Установить HTTPS-сертификат». OpenKKM добавит сертификат в доверенные для текущего пользователя Windows. Перезапустите браузер и откройте <code>https://localhost:5894</code>. Если порт меняли, подставьте свой. Проверьте, что страница открывается без предупреждения.</p>
          <p><strong>Basic Auth.</strong> На вкладке «Безопасность и HTTPS» раскройте «Пароль и доступ для сайтов». Задайте логин и пароль для API и укажите те же данные в учётной системе. Пустой логин отключает проверку пароля. Для передачи учётных данных используйте HTTPS. При ответе <code>401</code> сверьте логин и пароль на обеих сторонах.</p>
          <p><strong>CORS.</strong> В том же блоке внесите в список «Разрешённые сайты» адрес веб-кассы со схемой и портом, если он нестандартный, по одному адресу в строке. Например, для страницы <code>https://pos.example:8443/sale</code> укажите <code>https://pos.example:8443</code>. При пустом списке любой сайт по HTTP или HTTPS может обращаться к <code>/Execute</code> и <code>/health</code>. Настройки <code>/api/*</code> всегда защищены и доступны из браузера только с локальных страниц или со страницы самого OpenKKM. Для строгого белого списка укажите домены своей CRM. Учётные системы, которые обращаются к <code>POST /Execute</code> не из браузера (1С, службы, скрипты), работают без изменений. Сохраните настройки и обновите страницу веб-кассы. Если веб-касса работает через расширение OpenKKM, после изменения списка на вкладке «Браузеры» нажмите «Установить расширение» ещё раз и перезагрузите расширение. Если браузер всё ещё блокирует запрос, проверьте вкладку «Браузеры».</p>
          <p><strong>Защита настроек.</strong> Изменять настройки OpenKKM из браузера можно только со страницы самого OpenKKM: каждый такой запрос подписывается служебным токеном страницы. Страницы с других адресов не могут менять устройства, пароль, обновления или остановить сервер, даже если их адрес внесён в список CORS. Страница настроек не открывается внутри чужих сайтов (во фрейме). Если сервер доступен по имени компьютера в локальной сети, задайте пароль Basic Auth или внесите адрес в список разрешённых источников — запросы с неизвестными доменными именами отклоняются для защиты от атаки DNS rebinding.</p>
        </details>
        <details class="card">
          <summary>Решение частых проблем</summary>
          <p><strong>При входе в Windows появляется окно «Не удается найти файл сценария … openkkm-autostart.vbs».</strong> Автозапуск указывает на удалённую копию OpenKKM, поэтому программа сама не включается. Нажмите «OK». Запустите установленный OpenKKM последней версии или <a href="https://github.com/matacoder/openkkm/releases/latest" target="_blank" rel="noopener">скачайте его заново</a>. На вкладке «Система» проверьте «Автозапуск»: если там написано «Автозапуск сломан», нажмите «Исправить». Перезагрузите компьютер: окно больше не появится, а OpenKKM включится сам.</p>
          <p><strong>«Автозапуск отключён в Windows».</strong> OpenKKM отключили в Диспетчере задач. Нажмите Ctrl + Shift + Esc, откройте «Автозагрузку», выберите OpenKKM и нажмите «Включить». Затем на вкладке «Система» нажмите «Проверить снова».</p>
          <p><strong>Порт занят.</strong> Завершите текущую операцию. Откройте «Диагностика и починка» и проверьте, какая программа удерживает COM- или USB-порт. Закройте лишнюю тестовую утилиту или вторую копию программы. Если порт нужен банковской службе DualConnector, проверьте выбранный режим подключения перед остановкой службы. Повторите проверку связи.</p>
          <p><strong>Как обновить OpenKKM?</strong> Кнопка обновления стоит вверху страницы рядом с номером версии. Когда выходит новая версия, на ней написано «Обновить», а над разделами появляется синяя полоса с кнопкой «Установить». Все настройки обновления собраны на вкладке «Система», под «Основными параметрами».</p>
          <p><strong>«Обновление отложено» или «Смена открыта».</strong> При открытой смене OpenKKM откладывает установку обновления. Продолжайте работу. После последнего чека закройте смену, проверьте отчёт и повторите обновление до открытия следующей смены.</p>
          <p><strong>Как отправить журнал в поддержку?</strong> Самый простой способ: на вкладке «Логи» или «Диагностика и починка» нажмите «Собрать диагностический архив» и отправьте файл на <a href="mailto:d@mtkv.ru">d@mtkv.ru</a>. Пароли и персональные данные в нём скрыты. Если нужен сам журнал, на вкладке «Логи» выберите файл за день сбоя и нажмите «Скачать .log». Кнопка «Папка логов» открывает каталог журналов. Обычный путь — <code>%LOCALAPPDATA%\OpenKKM\data\logs</code>.</p>
          <p>Скопируйте строки за несколько минут до и после ошибки. Удалите пароли, ключи, данные покупателей, реквизиты карт и полные коды маркировки. Отправьте фрагмент на <a href="mailto:d@mtkv.ru" target="_blank" rel="noopener">d@mtkv.ru</a>. Укажите время сбоя, версию OpenKKM, модель оборудования, действие и текст ошибки.</p>
        </details>
        <details class="card">
          <summary>Для разработчиков и связь с поддержкой</summary>
          <p><strong>Команды API.</strong> Откройте <a href="/swagger" target="_blank" rel="noopener">справочник API</a>. Для проверки состояния первой кассы отправьте на <code>POST /Execute</code> запрос <code>{"Command":"GetDataKKT","NumDevice":1}</code>. Замените номер на номер устройства из настроек.</p>
          <p><strong>Как избежать повторной оплаты?</strong> Для каждой новой операции формируйте уникальный UUID в <code>IdCommand</code>. Для долгой операции с <code>WaitTimeout: 0</code> (или через <code>POST /Execute/async</code>) ответ <code>Status = 1</code> означает, что выполнение продолжается. Запросите результат командой <code>GetRezult</code> с тем же <code>IdCommand</code> до принятия решения о повторе.</p>
          <p>Разработчик — Денис Матаков (<a href="https://mtkv.ru" target="_blank" rel="noopener">МТКВ</a>) · <a href="mailto:d@mtkv.ru" target="_blank" rel="noopener">d@mtkv.ru</a> · <a href="https://github.com/matacoder/openkkm" target="_blank" rel="noopener">Проект на GitHub</a>.</p>
        </details>
      </div>
    </div>
  </section>
</div>

<div id="toast" class="toast"></div>
<footer>
  OpenKKM <span id="footer-ver"></span> · локальный кассовый сервер
</footer>

<script>
let wizardStep = 1;
let wizardCandidates = [];
let currentDevices = [];
let lastAtolDriverInstalled = true;
let scanTimerId = null;
let driverPollTimerId = null;

function initTheme() {
  const qp = new URLSearchParams(location.search).get("theme");
  if (qp === "light" || qp === "dark") {
    document.documentElement.setAttribute("data-theme", qp);
    return;
  }
  const saved = localStorage.getItem("openkkm_theme");
  const prefersDark = window.matchMedia && window.matchMedia("(prefers-color-scheme: dark)").matches;
  document.documentElement.setAttribute("data-theme", saved || (prefersDark ? "dark" : "light"));
}
function toggleTheme() {
  const cur = document.documentElement.getAttribute("data-theme") || "light";
  const next = cur === "dark" ? "light" : "dark";
  document.documentElement.setAttribute("data-theme", next);
  localStorage.setItem("openkkm_theme", next);
}
function csrfToken() {
  const meta = typeof document !== "undefined" && document.querySelector ? document.querySelector('meta[name="openkkm-csrf"]') : null;
  return meta ? meta.getAttribute("content") || "" : "";
}
async function apiFetch(url, options = {}) {
  let r;
  // CSRF-токен Web UI обязателен для изменяющих запросов /api/* из браузера.
  const headers = new Headers(options.headers || {});
  const token = csrfToken();
  if (token) headers.set("X-OpenKKM-CSRF", token);
  try { r = await fetch(url, { ...options, headers }); }
  catch (e) {
    if (e.name === "AbortError") throw e;
    if (e.name === "TimeoutError") throw new Error("Сервер не ответил вовремя. Повторите попытку.");
    throw new Error("Нет связи с сервером OpenKKM");
  }
  if (r.status === 401) {
    const err = new Error("Требуется авторизация (HTTP 401). Проверьте логин и пароль.");
    err.status = 401;
    throw err;
  }
  if (!r.ok) {
    let detail = "";
    try {
      const payload = await r.clone().json();
      detail = payload.error || payload.message || "";
    } catch {}
    const err = new Error(detail || ("Запрос не выполнен (HTTP " + r.status + "). Проверьте журнал сервера."));
    err.status = r.status;
    throw err;
  }
  return r;
}
async function apiJson(url, options) {
  const d = await (await apiFetch(url, options)).json();
  if (d.ok === false) throw new Error(d.error || d.message || "Операция не выполнена");
  return d;
}
function showFailure(e) {
  toast(e instanceof SyntaxError ? "Сервер вернул некорректный ответ" : e.message);
}
function toast(msg) {
  const el = document.getElementById("toast");
  el.textContent = msg;
  el.classList.add("show");
  setTimeout(() => el.classList.remove("show"), 3200);
}
function esc(s) {
  return String(s == null ? "" : s).replace(/&/g,"&amp;").replace(/</g,"&lt;").replace(/>/g,"&gt;").replace(/"/g,"&quot;");
}
// Текст с одной точкой в конце, чтобы за ним можно было продолжить фразу.
function sentence(s) {
  return String(s || "").replace(/[.\s]+$/, "") + ".";
}
// Ошибка с порядком действий («… Что сделать: 1) …; 2) …»): каждый шаг — с новой строки.
function escSteps(s) {
  const t = esc(s), mark = "Что сделать:", i = t.indexOf(mark);
  if (i < 0) return t;
  return t.slice(0, i) + "<br><b>" + mark + "</b>" + t.slice(i + mark.length).replace(/;?\s+(?=\d\) )/g, "<br>");
}
function stepsList(steps) {
  return steps && steps.length ? `<ol class="alert-steps">${steps.map(s => `<li>${esc(s)}</li>`).join("")}</ol>` : "";
}
// Предупреждение об устройстве: требование закона (с заголовком, сроком и шагами) или сбой.
function alertHtml(a) {
  const cls = a.severity === "error" ? "alert-bar error" : "alert-bar";
  const who = `№${a.num_device} ${esc(a.device_name)}`;
  if (!a.title) return `<div class="${cls}"><b>Внимание — ${who}</b>${esc(a.message)}</div>`;
  const due = a.due ? `<span class="badge warn">${esc(a.due)}</span>` : "";
  return `<div class="${cls}"><div class="alert-head"><b>${who} — ${esc(a.title)}</b>${due}</div>${esc(a.message)}${stepsList(a.steps)}</div>`;
}
// Чек, отклонённый до пробития: «Чек не пробит…. Причина. Что сделать: 1) …; 2) …».
function refusedCheckHtml(data) {
  const m = data.ErrorKind === "InvalidRequest" && /(Чек не пробит[^.]*)\.\s+(.+?)\s*Что сделать:\s*(.+)$/s.exec(data.Error || "");
  if (!m) return "";
  const steps = m[3].split(/;?\s*\d\)\s+/).filter(Boolean)
    .map(s => s.charAt(0).toUpperCase() + s.slice(1) + (/[.!?]$/.test(s) ? "" : "."));
  return `<div class="alert-bar error" role="alert" style="margin:0;"><div class="alert-head"><b>${esc(m[1])}</b></div>${esc(m[2])}${stepsList(steps)}</div>`;
}
(() => {
  const search = document.getElementById("help-search");
  const status = document.getElementById("help-status");
  const normalize = text => text.toLowerCase().replace(/ё/g, "е");
  const topics = Array.from(document.querySelectorAll("#help-topics details"), panel => ({
    panel, text: normalize(panel.textContent)
  }));
  let filtering = false;
  function filterHelp() {
    const query = normalize(search.value.trim());
    const words = query.split(/\s+/);
    let count = 0;
    for (const topic of topics) {
      const panel = topic.panel;
      if (!filtering) topic.wasOpen = panel.open;
      panel.hidden = !words.every(word => topic.text.includes(word));
      panel.open = query ? !panel.hidden : topic.wasOpen;
      if (!panel.hidden) count++;
    }
    filtering = Boolean(query);
    status.textContent = !query ? "" : count
      ? "Найдено разделов: " + count + " из " + topics.length
      : "Ничего не найдено. Попробуйте другое слово или очистите поиск.";
  }
  search.addEventListener("input", filterHelp);
  filterHelp();
})();

let activeTab = "devices";
function toggleNav(open = !document.getElementById("sidebar").classList.contains("open")) {
  document.getElementById("sidebar").classList.toggle("open", open);
  document.getElementById("nav-toggle").setAttribute("aria-expanded", String(open));
}
function switchTab(id, btn = document.querySelector('[data-tab="' + id + '"]')) {
  activeTab = id;
  document.querySelectorAll(".tab-pane").forEach(p => p.classList.remove("active"));
  document.querySelectorAll(".nav-item").forEach(n => { n.classList.remove("active"); n.removeAttribute("aria-current"); });
  const pane = document.getElementById("tab-" + id);
  if (pane) pane.classList.add("active");
  if (btn) {
    btn.classList.add("active");
    btn.setAttribute("aria-current", "page");
    document.getElementById("nav-current").innerHTML = btn.innerHTML;
  }
  toggleNav(false);
  // Адрес вкладки переживает перезагрузку страницы (в том числе после обновления).
  history.replaceState(null, "", "#" + id);
  renderUpdateBanner();
  if (id === "diagnostics") loadDiagnosticsPanel();
  if (id === "drivers") loadDriversPanel();
  if (id === "marking") loadPermitRegim();
  if (id === "browsers") loadBrowsersPanel();
  if (id === "security") loadSecurityPanel();
  if (id === "system") loadSystemPanel();
  if (id === "logs") loadLogsPanel();
}

/* ==================== WIZARD ==================== */
let wizardOptions;
function setWizardOptions(st) {
  wizardOptions = st;
  document.getElementById("wiz-autostart").checked = !!st.auto_start;
  document.getElementById("wiz-updater").checked = !!st.updater_enabled;
  document.getElementById("wiz-telemetry").checked = !!st.telemetry_enabled;
}
async function openWizard(step = 1, status = null) {
  try { setWizardOptions(status || await apiJson("/api/wizard/status", {cache:"no-store"})); }
  catch (e) { showFailure(e); return; }
  toggleNav(false);
  document.getElementById("settings-view").classList.add("hidden");
  document.getElementById("top-update").classList.add("hidden");
  document.getElementById("wizard-view").classList.remove("hidden");
  goStep(step);
}
function showSettings() {
  document.getElementById("settings-view").classList.remove("hidden");
  document.getElementById("top-update").classList.remove("hidden");
  refreshAll();
  startDevicesAutoPoll();
  startUpdateStatusPoll();
}
function closeWizard() {
  stopDriverAutoPoll();
  document.getElementById("wizard-view").classList.add("hidden");
  if (location.pathname === "/setup") history.replaceState(null, "", "/");
  showSettings();
}
function goStep(step) {
  if (step !== 1) stopDriverAutoPoll();
  wizardStep = step;
  document.getElementById("wiz-test-raw-wrap").classList.add("hidden");
  for (let i = 1; i <= 5; i++) {
    document.getElementById("wstep-" + i).classList.toggle("hidden", i !== step);
    const pill = document.getElementById("sp-" + i);
    pill.classList.remove("active", "done");
    if (i < step) pill.classList.add("done");
    if (i === step) pill.classList.add("active");
  }
  if (step === 1) loadWizardDrivers(false);
  if (step === 2) scanWizardDevices();
  if (step === 4) { loadWizardBrowsers(); loadSecurityPanel(true); }
  if (step === 5) loadWizardTestDevices();
}

function renderDriversHtml(report) {
  return (report.drivers || []).map(d => {
    const cls = d.status === "ok" ? "ok" : (d.status === "warn" ? "warn" : "err");
    const badgeText = d.installed
      ? ("Установлен" + (d.version ? " · " + d.version : ""))
      : (d.id === "atol_dto10" && d.status === "warn"
          ? "Нужна 64-битная версия"
          : (d.status === "warn" ? (d.version || "Не подключено") : "Не установлен"));
    const linksHtml = (d.links || []).map(l =>
      `<a class="btn sm" href="${esc(l.url)}" target="_blank" rel="noopener">${esc(l.label)} ↗</a>`
    ).join("");
    return `
      <div class="item-card">
        <div class="item-row">
          <div class="item-title">${esc(d.name)}</div>
          <span class="badge ${cls}">${esc(badgeText)}</span>
        </div>
        <div class="meta">${esc(d.summary)}</div>
        ${d.path ? `<div class="meta">Путь: <code>${esc(d.path)}</code></div>` : ""}
        <div class="callout ${d.installed ? "ok" : "warn"}"><b>Что делать:</b> ${esc(d.recommendation)}</div>
        ${linksHtml ? `<div class="link-list">${linksHtml}</div>` : ""}
      </div>`;
  }).join("") || `<div class="callout warn">Не удалось получить список драйверов. Нажмите «Проверить снова».</div>`;
}

function stopDriverAutoPoll() {
  if (driverPollTimerId) {
    clearInterval(driverPollTimerId);
    driverPollTimerId = null;
  }
}

function startDriverAutoPoll() {
  if (driverPollTimerId) return;
  driverPollTimerId = setInterval(() => {
    const wizOpen = !document.getElementById("wizard-view").classList.contains("hidden");
    if (!wizOpen || wizardStep !== 1) {
      stopDriverAutoPoll();
      return;
    }
    loadWizardDrivers(true);
  }, 3000);
}

window.addEventListener("focus", () => {
  const wizOpen = !document.getElementById("wizard-view").classList.contains("hidden");
  if (wizOpen && wizardStep === 1 && !lastAtolDriverInstalled) {
    loadWizardDrivers(true);
  }
});

function renderWizardDriversHtml(report) {
  const drivers = report.drivers || [];
  const atol = drivers.find(d => d.id === "atol_dto10");
  const inpas = drivers.find(d => d.id === "inpas_smartsale");
  const wasInstalled = lastAtolDriverInstalled;
  lastAtolDriverInstalled = !!(atol && atol.installed);

  const lead = document.getElementById("wiz-drv-lead");
  const nextBtn = document.getElementById("wiz-next-1");
  const recheckRow = document.getElementById("wiz-drv-recheck-row");

  let html = "";
  if (atol && !atol.installed) {
    const is32 = atol.status === "warn";
    const dtoUrl = (atol.links && atol.links[0] && atol.links[0].url) || "https://fs.atol.ru/";
    lead.textContent = "Если у вас касса АТОЛ, сначала установите её драйвер. Если кассы АТОЛ нет, нажмите «Продолжить без драйвера АТОЛ».";
    nextBtn.textContent = "Продолжить без драйвера АТОЛ →";
    recheckRow.classList.add("hidden");
    startDriverAutoPoll();
    html += `
      <div class="wiz-action-card">
        <div class="item-row" style="margin-bottom:6px;">
          <h3>${is32 ? "Нужен 64-битный драйвер кассы АТОЛ (ДТО 10 x64)" : "Установите драйвер кассы АТОЛ (ДТО 10 x64)"}</h3>
          <span class="badge warn">${is32 ? "Стоит 32-бит — нужна x64" : "Не установлен"}</span>
        </div>
        <p>${is32
          ? "Сейчас на компьютере стоит 32-битная версия, из-за чего OpenKKM не сможет автоматически найти кассу АТОЛ по USB на следующем шаге."
          : "Без 64-битного драйвера ДТО 10 касса АТОЛ по USB не найдётся автоматически."
        }</p>
        <ol class="wiz-steps">
          <li>Нажмите кнопку ниже — откроется сразу раздел <b>ДТО 10.x</b> на <b>fs.atol.ru</b></li>
          <li>Скачайте <code>KKT10-…-windows64-setup</code> <span class="hint">(Инсталлер x64, ~240 МБ)</span> и установите его</li>
          <li>Окно обновится само сразу после установки <span class="hint">(проверяем каждые 3 сек)</span></li>
        </ol>
        <div class="actions">
          <a class="btn primary" href="${esc(dtoUrl)}" target="_blank" rel="noopener">Открыть ДТО 10.x на fs.atol.ru ↗</a>
          <button class="btn" onclick="loadWizardDrivers(false)">Проверить сейчас</button>
          <span class="meta" style="display:inline-flex;align-items:center;gap:6px;"><span class="spinner" style="width:13px;height:13px;border-width:1.8px;"></span>Ждём установку…</span>
        </div>
      </div>`;
  } else if (atol) {
    stopDriverAutoPoll();
    if (!wasInstalled) {
      toast("Драйвер АТОЛ ДТО 10" + (atol.version ? (" (" + atol.version + ")") : "") + " установлен и готов!");
    }
    lead.textContent = "Все нужные драйверы готовы — можно переходить к поиску касс и терминалов.";
    nextBtn.textContent = "Далее: найти кассы →";
    recheckRow.classList.remove("hidden");
    html += `
      <div class="wiz-ok-row">
        <div class="wiz-ok-left"><span class="dot-ok"></span>Драйвер кассы АТОЛ (ДТО 10 x64)</div>
        <span class="badge ok">${esc(atol.version ? ("v" + atol.version + " · Готово") : "Установлен · Готово")}</span>
      </div>`;
  }

  if (inpas) {
    html += `
      <div class="wiz-ok-row">
        <div class="wiz-ok-left"><span class="dot-ok"></span>Терминалы INPAS SmartSale (PAX / Verifone)</div>
        <span class="badge ok">Встроен в OpenKKM · Готово</span>
      </div>`;
  }

  return html || `<div class="meta">Не удалось получить список драйверов.</div>`;
}

let wizardConflictRequests = [0, 0];
let wizardFixBusy = false;
async function loadWizardConflicts(rescanAfter = false) {
  const index = rescanAfter ? 1 : 0;
  const request = ++wizardConflictRequests[index];
  const box = document.getElementById(rescanAfter ? "wiz-step2-conflicts" : "wiz-conflicts-box");
  const hint = document.getElementById("wiz-conflicts-hint");
  box.textContent = "Проверяем, свободны ли порты и оборудование…";
  if (!rescanAfter) hint.classList.add("hidden");
  try {
    const report = await apiJson("/api/diagnostics", {cache:"no-store", signal:AbortSignal.timeout(35000)});
    if (request !== wizardConflictRequests[index]) return;
    const foundDevice = rescanAfter && wizardCandidates.some(device => !device.is_emulator);
    const checks = (report.checks || []).filter(c =>
      (c.severity === "error" || c.severity === "warn") &&
      !(foundDevice && c.severity === "warn" && c.id.startsWith("busy-com-")) &&
      /^(port-owner-|busy-com-|svc-atol-|svc-watchdog-|proc-)/.test(c.id));
    if (!rescanAfter) hint.classList.toggle("hidden", !checks.length);
    box.innerHTML = checks.length ? `
      <div class="callout warn"><b>Перед поиском касс освободите порт и оборудование</b>
        ${checks.map((c, i) => `<div class="item-card">
          <strong>${esc(c.title)}</strong>
          <div class="meta">${esc(c.details)}</div>
          <div>${esc(c.recommendation)}</div>
          ${c.fix ? `<button class="btn warn sm" data-fix="${i}">${esc(c.fix.label || "Остановить и отключить автозапуск")}</button>` : ""}
        </div>`).join("")}
      </div>` : "";
    for (const button of box.querySelectorAll("button[data-fix]")) {
      const fix = checks[button.dataset.fix].fix;
      button.onclick = () => fixWizardConflict(fix.action, fix.target, fix.confirm, rescanAfter);
    }
  } catch (e) {
    if (request === wizardConflictRequests[index]) box.innerHTML = `<div class="callout warn">Не удалось проверить порты. ${esc(e.message)}</div>`;
  }
}

async function fixWizardConflict(action, target, confirmMsg, rescanAfter) {
  if (wizardFixBusy || (confirmMsg && !window.confirm(confirmMsg))) return;
  wizardFixBusy = true;
  toast("Устраняем конфликт…");
  try {
    const result = await apiJson("/api/diagnostics/fix", {
      method:"POST", headers:{"Content-Type":"application/json"},
      body:JSON.stringify({action, target})
    });
    toast(result.message || "Конфликт устранён");
    if (rescanAfter) await scanWizardDevices();
    else await loadWizardConflicts();
  } catch (e) {
    showFailure(e);
    await loadWizardConflicts(rescanAfter);
  } finally {
    wizardFixBusy = false;
  }
}

async function loadWizardDrivers(silent = false) {
  const conflicts = silent ? null : loadWizardConflicts();
  const el = document.getElementById("wiz-drivers-list");
  if (!silent) {
    el.innerHTML = `<div class="wiz-ok-row"><div class="wiz-ok-left"><span class="spinner"></span>Проверка установленных драйверов…</div></div>`;
  }
  try {
    const r = await apiFetch("/api/drivers", {signal: AbortSignal.timeout(15000)});
    const report = await r.json();
    el.innerHTML = renderWizardDriversHtml(report);
  } catch (e) {
    stopDriverAutoPoll();
    document.getElementById("wiz-drv-lead").textContent = "Проверка не удалась, но настройку можно продолжить. К драйверам легко вернуться позже на вкладке «Драйверы».";
    document.getElementById("wiz-next-1").textContent = "Продолжить без проверки →";
    el.innerHTML = `<div class="callout warn"><b>Не удалось проверить драйверы.</b> ${esc(e.message)}<div class="actions"><button class="btn" onclick="loadWizardDrivers()">Проверить снова</button></div></div>`;
  }
  await conflicts;
}

async function scanWizardDevices() {
  ++wizardConflictRequests[1];
  wizardCandidates = [];
  document.getElementById("wiz-step2-conflicts").textContent = "";
  const listEl = document.getElementById("wiz-devices-list");
  const btn = document.getElementById("wiz-scan-btn");
  const nextBtn = document.getElementById("wiz-next-2");
  const note = document.getElementById("wiz-scan-note");
  const atolHint = document.getElementById("wiz-atol-missing-hint");

  if (scanTimerId) { clearInterval(scanTimerId); scanTimerId = null; }
  btn.disabled = true;
  if (nextBtn) nextBtn.disabled = true;
  if (atolHint) atolHint.classList.add("hidden");

  const t0 = performance.now();
  note.textContent = "Идёт сканирование…";
  listEl.innerHTML = `
    <div class="scan-box">
      <div class="scan-head">
        <div class="scan-title"><span class="spinner"></span>Идёт поиск касс и терминалов…</div>
        <span class="meta" id="scan-elapsed">0 сек</span>
      </div>
      <div class="prog-track"><div class="prog-fill" id="scan-prog" style="width:12%"></div></div>
      <div class="meta" id="scan-phase">Этап 1 из 2: проверка USB-портов и COM-подключений (обычно 3–10 сек)…</div>
    </div>`;

  scanTimerId = setInterval(() => {
    const sec = Math.floor((performance.now() - t0) / 1000);
    const elEl = document.getElementById("scan-elapsed");
    const progEl = document.getElementById("scan-prog");
    const phaseEl = document.getElementById("scan-phase");
    if (elEl) elEl.textContent = sec + " сек";
    if (progEl) {
      const pct = Math.min(92, 12 + sec * 9);
      progEl.style.width = pct + "%";
    }
    if (phaseEl) {
      if (sec >= 6) {
        phaseEl.textContent = "Завершаем опрос портов и локальной сети (почти готово)…";
      } else if (sec >= 2) {
        phaseEl.textContent = "Этап 2 из 2: поиск терминалов INPAS и касс в локальной сети…";
      }
    }
  }, 500);

  try {
    const r = await apiFetch("/api/wizard/scan", { method: "POST" });
    const data = await r.json();
    wizardCandidates = data.candidates || [];
    const elapsedSec = ((performance.now() - t0) / 1000).toFixed(1).replace(".", ",");
    note.textContent = `Готово за ${elapsedSec} сек · Найдено устройств: ${wizardCandidates.length}`;
    renderWizardCandidates();
    if (atolHint) {
      const hasAtol = wizardCandidates.some(c => c.kind === "Atol5" || String(c.kind_label || "").includes("АТОЛ"));
      atolHint.classList.toggle("hidden", lastAtolDriverInstalled || hasAtol);
    }
  } catch (e) {
    note.textContent = "";
    listEl.innerHTML = `<div class="callout warn"><b>Поиск не удался.</b> ${esc(sentence(e.message))} Нажмите «Искать снова». Уже настроенные устройства не изменятся.</div>`;
    setWizardDevicesNext();
  } finally {
    if (scanTimerId) { clearInterval(scanTimerId); scanTimerId = null; }
    btn.disabled = false;
    if (nextBtn) nextBtn.disabled = false;
  }
  await loadWizardConflicts(true);
}

function setWizardDevicesNext() {
  const btn = document.getElementById("wiz-next-2");
  if (btn) btn.textContent = wizardCandidates.some(c => c.selected) ?"Сохранить выбранные →" : "Продолжить без устройств →";
}
function renderWizardCandidates() {
  const el = document.getElementById("wiz-devices-list");
  setWizardDevicesNext();
  if (!wizardCandidates.length) {
    el.innerHTML = `<div class="callout warn"><b>Кассы и терминалы не найдены.</b> Проверьте питание и кабель и нажмите «Искать снова». Можно продолжить и без них: устройство легко добавить позже на вкладке «Устройства».</div>`;
    return;
  }
  el.innerHTML = wizardCandidates.map((c, idx) => {
    const tag = c.is_network ? `<span class="badge info">По сети</span>` : (c.is_emulator ? `<span class="badge warn">Учебное устройство</span>` : `<span class="badge ok">По кабелю</span>`);
    return `
      <div class="cand-card ${c.selected ? "selected" : ""}" id="cand-wrap-${idx}">
        <label class="cand-hit"><input class="cand-check" type="checkbox" aria-label="Подключить ${esc(c.kind_label)}" ${c.selected ? "checked" : ""} onchange="toggleCand(${idx}, this.checked)" /></label>
        <div class="cand-body">
          <div class="item-row">
            <div class="item-title"><span>${esc(c.kind_label)}</span>${tag}<span class="meta">№${c.num_device}</span></div>
            <span class="meta">${esc(c.transport_summary)}</span>
          </div>
          <div class="meta" style="margin-top:4px;">${esc(c.details)}</div>
          <div class="label-row">
            <span class="meta">Название:</span>
            <input type="text" aria-label="Название устройства" value="${esc(c.label)}" oninput="wizardCandidates[${idx}].label = this.value" placeholder="Например: Касса 1 (Зал)" />
          </div>
        </div>
      </div>`;
  }).join("");
}

function toggleCand(idx, checked) {
  wizardCandidates[idx].selected = checked;
  document.getElementById("cand-wrap-" + idx).classList.toggle("selected", checked);
  setWizardDevicesNext();
}

async function applyWizardDevicesAndNext() {
  // Пустой список (поиск не удался, ничего не найдено или не выбрано) не отправляется:
  // сервер заменил бы им уже настроенные устройства.
  const selected = wizardCandidates.filter(c => c.selected);
  if (!selected.length) { goStep(3); return; }
  try {
    const r = await apiFetch("/api/wizard/apply-devices", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ devices: selected })
    });
    const data = await r.json();
    if (!data.ok) { toast("Ошибка: " + (data.error || "")); return; }
    toast(`Сохранено устройств: ${selected.length}`);
    goStep(3);
  } catch (e) { showFailure(e); }
}

async function applyWizardSystemAndNext() {
  try {
    await apiJson("/api/wizard/apply-system", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({
        auto_start: document.getElementById("wiz-autostart").checked,
        updater_enabled: document.getElementById("wiz-updater").checked,
        telemetry_enabled: document.getElementById("wiz-telemetry").checked
      })
    });
    const wanted = document.getElementById("wiz-telemetry").checked;
    const status = await apiJson("/api/wizard/status", {cache:"no-store"});
    setWizardOptions(status);
    toast(wanted && !status.telemetry_enabled ? "Отчёты об ошибках выключены в настройках сервера" : "Настройки сохранены");
    goStep(4);
  } catch (e) { setWizardOptions(wizardOptions); showFailure(e); }
}

function renderBrowsersHtml(st, compact = false) {
  const all = st.browsers || [];
  const installed = all.filter(b => b.installed);
  const missing = all.filter(b => !b.installed);

  const list = installed.map(b => {
    const status = b.host_registered
      ? `<span class="badge ok">Настроен</span>`
      : `<span class="badge warn">Не настроен</span>`;
    const openBtn = `<button class="btn sm" title="${esc(b.extensions_url)}" onclick="openBrowserExt('${esc(b.id)}')">Открыть страницу расширений</button>`;
    return `
      <div class="item-card">
        <div class="item-row">
          <div class="item-title">${esc(b.name)}</div>
          <div class="actions">${status}${openBtn}</div>
        </div>
        ${!compact && b.exe_path ? `<div class="meta">${esc(b.exe_path)}</div>` : ""}
      </div>`;
  }).join("");

  const emptyNote = !installed.length
    ? `<div class="callout"><b>Подходящих браузеров нет.</b> Установите Chrome, Яндекс Браузер, Edge или Firefox и откройте этот раздел снова.</div>`
    : "";
  const missingNote = installed.length && missing.length
    ? `<div class="meta">Нет на этом компьютере: ${missing.map(b => esc(b.name)).join(", ")}</div>`
    : "";
  const extInfo = (!compact && st.extension_ready)
    ? `<div class="callout ok"><b>Файлы расширения готовы.</b> Откройте страницу расширений браузера, включите «Режим разработчика», нажмите «Загрузить распакованное расширение» и выберите папку <code>${esc(st.extension_dir)}</code></div>`
    : "";
  return extInfo + (list || emptyNote) + missingNote;
}

async function loadWizardBrowsers() {
  try {
    const st = await (await apiFetch("/api/browsers")).json();
    document.getElementById("wiz-browsers-box").innerHTML = renderBrowsersHtml(st, true);
    document.getElementById("wiz-browser-howto").classList.toggle("hidden", !st.extension_ready);
  } catch (e) { showFailure(e); }
}

async function installBrowsersNow(inWizard) {
  try {
    const data = await (await apiFetch("/api/browsers/install", { method: "POST" })).json();
    if (!data.ok) { toast("Ошибка: " + (data.error || "")); return; }
    toast("Файлы расширения готовы. Загрузите расширение в браузер");
    if (inWizard) {
      document.getElementById("wiz-browsers-box").innerHTML = renderBrowsersHtml(data.status, true);
      document.getElementById("wiz-browser-howto").classList.remove("hidden");
    } else {
      document.getElementById("browsers-panel").innerHTML = renderBrowsersHtml(data.status, false);
    }
  } catch (e) { showFailure(e); }
}

async function openExtFolder() {
  try {
    const data = await (await apiFetch("/api/browsers/open-folder", { method: "POST" })).json();
    if (!data.ok) toast(data.error || "Сначала нажмите «Установить расширение»");
  } catch (e) { showFailure(e); }
}
async function openBrowserExt(id) {
  try {
    await apiJson("/api/browsers/open-page/" + encodeURIComponent(id), { method: "POST" });
    toast("Открыта страница расширений браузера");
  } catch (e) { showFailure(e); }
}
let wizardTestDevices = [];
let wizardTestResults = {};

async function loadWizardTestDevices() {
  try {
    const data = await (await apiFetch("/api/devices")).json();
    wizardTestDevices = data.configs || [];
    wizardTestResults = {};
    document.getElementById("wiz-all-ok-banner").classList.add("hidden");
    renderWizardTestCards();
  } catch (e) { showFailure(e); }
}

function isWizardFiscal(kind) {
  return ["Atol5", "DreamkasPirit", "ShtrihM", "KktEmulator"].includes(kind);
}
function isWizardTerminal(kind) {
  return ["InpasSmartSale", "SberbankPilot", "GateEmulator"].includes(kind);
}
function renderWizardTestCards() {
  const listEl = document.getElementById("wiz-test-devices-list");
  if (!wizardTestDevices.length) {
    listEl.innerHTML = `<div class="callout warn"><b>Проверять пока нечего.</b> Вернитесь к поиску касс или завершите мастер и добавьте устройство позже.<div class="actions"><button class="btn" onclick="goStep(2)">← К поиску касс</button></div></div>`;
    document.getElementById("wiz-check-all-btn").classList.add("hidden");
    return;
  }
  document.getElementById("wiz-check-all-btn").classList.remove("hidden");
  listEl.innerHTML = wizardTestDevices.map(d => {
    const isFiscal = isWizardFiscal(d.kind);
    const res = wizardTestResults[d.num_device];
    const badge = !res
      ? `<span class="badge">Не проверено</span>`
      : (res.loading
          ? `<span class="badge info">Проверка…</span>`
          : (res.ok ? `<span class="badge ok">Работает</span>` : `<span class="badge err">Ошибка</span>`));
    const actions = isFiscal
      ? `<button class="btn sm ok" onclick="runWizardDeviceCheck(${d.num_device}, 'XReport')">Напечатать X-отчёт</button>
         <button class="btn sm" onclick="runWizardDeviceCheck(${d.num_device}, 'GetDataKKT')">Проверить состояние</button>`
      : `<button class="btn sm ok" onclick="runWizardDeviceCheck(${d.num_device}, 'DeviceTest')">Проверить связь${isWizardTerminal(d.kind) ? " с терминалом" : " с устройством"}</button>`;
    const detailHtml = res && res.html ? `<div style="margin-top:6px;">${res.html}</div>` : "";
    return `
      <div class="item-card">
        <div class="item-row">
          <div>
            <div class="item-title"><span class="badge info">№${d.num_device}</span> ${esc(d.name)}</div>
            <div class="meta">${esc(deviceKindLabel(d.kind))}</div>
          </div>
          ${badge}
        </div>
        <div class="actions">${actions}</div>
        ${detailHtml}
      </div>`;
  }).join("");

  const allChecked = wizardTestDevices.length > 0 && wizardTestDevices.every(d => wizardTestResults[d.num_device] && wizardTestResults[d.num_device].ok);
  document.getElementById("wiz-all-ok-banner").classList.toggle("hidden", !allChecked);
}

function commandState(data) {
  if (data?.Indeterminate) return {unknown:true, label:"Исход неизвестен", tone:"warn"};
  switch (data?.Status) {
    case 0: return {ok:true, label:"Выполнено", tone:"ok"};
    case 5: return {ok:true, label:"Ранее выполнено", tone:"ok"};
    case 1: return {pending:true, label:"Выполняется", tone:"warn"};
    case 3: return {label:"Не найдено", tone:"err"};
    default: return {label:"Ошибка", tone:"err"};
  }
}
function commandNotice(data) {
  const warning = data?.Warning ? `<div role="alert" class="alert-bar error"><b>Внимание!</b> ${esc(data.Warning)}</div>` : "";
  if (data?.Indeterminate) {
    const reason = data.Error ? `<br><small>${escSteps(data.Error)}</small>` : "";
    return warning + `<div role="alert" class="callout"><b>Исход операции неизвестен — требуется сверка.</b> Чек или оплата могли пройти. Не повторяйте операцию с новым IdCommand: запросите GetRezult по IdCommand <code>${esc(data.IdCommand)}</code> и сверьте последний документ на ККТ и операции терминала.${reason}</div>`;
  }
  const reconcile = data?.RequiresReconciliation ? `<div role="alert" class="callout"><b>Требуется сверка</b> с ККТ/терминалом перед повтором операции.</div>` : "";
  const hint = (data?.ErrorKind === "ReconciliationRequired" || data?.ErrorKind === "DeviceBusy") && data?.Message ? `<div class="callout">${esc(data.Message)}</div>` : "";
  return warning + reconcile + hint + (data?.Status === 1 ? `<div class="callout">Выполняется. Не повторяйте команду. Проверьте результат через GetRezult по IdCommand <code>${esc(data.IdCommand)}</code></div>` : "");
}

function buildDeviceResultHtml(isFiscal, cmd, data, terminal) {
  const {ok,pending,unknown} = commandState(data);
  if (pending || unknown) return {ok:false, html:commandNotice(data)};
  if (!ok) {
    const errText = (data && data.Error) ? data.Error : "Устройство не ответило или вернуло ошибку.";
    return { ok: false, html: commandNotice(data) + `<div class="alert-bar error" style="margin:0;"><b>Не удалось проверить</b>${escSteps(errText)}</div>` };
  }
  const info = data.Info || {};
  const rows = [];
  if (typeof info.SessionState === "number") {
    const stMap = { 0: "Неизвестно (не удалось прочитать)", 1: "Закрыта", 2: "Открыта", 3: "Истекла (>24ч — нужно закрыть)" };
    rows.push(`<div><b>Смена:</b> ${esc(stMap[info.SessionState] || ("код " + info.SessionState))}</div>`);
  }
  if (typeof info.FN_IsFiscal === "boolean") {
    const ffd = info.FFDVersion ? ` · ФФД ${info.FFDVersion}` : "";
    const endDate = info.FN_DateEnd ? ` · до ${String(info.FN_DateEnd).slice(0, 10)}` : "";
    rows.push(`<div><b>ФН:</b> ${info.FN_IsFiscal ? "Фискализирован" : "Не фискализирован"}${esc(ffd + endDate)}</div>`);
  }
  if (typeof info.OFD_NumErrorDoc === "number") {
    const ofdMsg = info.OFD_NumErrorDoc === 0
      ? "0 неотправленных чеков"
      : `Не отправлено документов: ${info.OFD_NumErrorDoc}`;
    rows.push(`<div><b>ОФД:</b> ${esc(ofdMsg)}</div>`);
  }
  if (typeof info.PaperOver === "boolean") {
    rows.push(`<div><b>Бумага:</b> ${info.PaperOver ? "Закончилась" : "В норме"}</div>`);
  }
  if (info.FirmwareVersion) {
    rows.push(`<div><b>Прошивка:</b> ${esc(info.FirmwareVersion)}</div>`);
  }
  if (data.TerminalID) {
    rows.push(`<div><b>Terminal ID:</b> ${esc(data.TerminalID)}</div>`);
  }
  const headline = isFiscal
    ? (cmd === "XReport" ? "X-отчёт отправлен на печать, касса работает" : "Касса на связи и готова к работе")
    : terminal ? "Банковский терминал на связи" : "Устройство на связи";
  const details = rows.length
    ? `<div class="result-lines">${rows.join("")}</div>`
    : "";
  return { ok: true, html: commandNotice(data) + `<div class="callout ok" style="margin:0;"><b>${headline}</b>${details}</div>` };
}

async function executeWithPoll(body, onProgress) {
  let data = await (await apiFetch("/Execute", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(body)
  })).json();
  if (body.Command === "GetRezult" && data.Rezult) {
    data = {...data.Rezult, Warning:data.Rezult.Warning || data.Warning, IdCommand:data.Rezult.IdCommand || data.IdCommand};
  }
  const idCmd = data.IdCommand || body.IdCommand;
  if (data.Status === 1) data.IdCommand = idCmd;
  let waited = 0;
  while (data.Status === 1 && idCmd && waited < 60) {
    if (onProgress) onProgress(waited, data);
    await new Promise(r => setTimeout(r, 1000));
    waited += 1;
    let poll;
    try {
      poll = await (await apiFetch("/Execute", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ Command: "GetRezult", IdCommand: idCmd })
      })).json();
    } catch { break; }
    const inner = poll?.Rezult || poll;
    if (typeof inner?.Status !== "number") break;
    if (inner.Warning || poll.Warning) data.Warning = inner.Warning || poll.Warning;
    if (inner.Indeterminate) {
      data = {...inner, IdCommand: inner.IdCommand || idCmd, Warning: inner.Warning || poll.Warning || data.Warning};
    }
    if (inner.Status !== 1) {
      data = {...inner, IdCommand: inner.IdCommand || idCmd, Warning: inner.Warning || poll.Warning || data.Warning};
      break;
    }
  }
  return data;
}

async function runWizardDeviceCheck(num, cmd) {
  const dev = wizardTestDevices.find(d => d.num_device === num);
  const isFiscal = isWizardFiscal(dev?.kind);
  wizardTestResults[num] = {
    loading: true,
    ok: false,
    html: `<div class="wiz-ok-row"><div class="wiz-ok-left"><span class="spinner"></span>${cmd === "XReport" ? "Печатаем X-отчёт…" : "Проверяем связь…"}</div></div>`
  };
  renderWizardTestCards();

  try {
    const body = { Command: cmd, NumDevice: num };
    if (cmd === "XReport") body.IdCommand = "wiz-x-" + Date.now();
    if (cmd === "DeviceTest") {
      body.IdCommand = "wiz-dt-" + Date.now();
      body.Timeout = 45;
    }
    const data = await executeWithPoll(body, (sec) => {
      wizardTestResults[num] = {
        loading: true,
        ok: false,
        html: `<div class="wiz-ok-row"><div class="wiz-ok-left"><span class="spinner"></span>Ожидаем ответ устройства… (${sec} сек)</div></div>`
      };
      renderWizardTestCards();
    });
    document.getElementById("wiz-test-raw-wrap").classList.remove("hidden");
    document.getElementById("wiz-test-out").textContent = JSON.stringify(data, null, 2);
    const parsed = buildDeviceResultHtml(isFiscal, cmd, data, isWizardTerminal(dev?.kind));
    wizardTestResults[num] = { loading: false, ok: parsed.ok, html: parsed.html };
  } catch (e) {
    wizardTestResults[num] = {
      loading: false,
      ok: false,
      html: `<div class="alert-bar error" style="margin:0;"><b>Ошибка соединения</b>${esc(e)}</div>`
    };
  }
  renderWizardTestCards();
}

async function runWizardCheckAll() {
  const btn = document.getElementById("wiz-check-all-btn");
  btn.disabled = true;
  try {
    for (const d of wizardTestDevices) {
      const isFiscal = isWizardFiscal(d.kind);
      await runWizardDeviceCheck(d.num_device, isFiscal ? "GetDataKKT" : "DeviceTest");
    }
    const allOk = wizardTestDevices.length > 0 && wizardTestDevices.every(d => wizardTestResults[d.num_device] && wizardTestResults[d.num_device].ok);
    toast(allOk ? "Всё оборудование проверено и работает" : "Проверка завершена, посмотрите статусы устройств");
  } finally {
    btn.disabled = false;
  }
}
async function finishWizard() {
  try {
    await apiJson("/api/wizard/complete", { method: "POST" });
    toast("Настройка завершена");
    closeWizard();
  } catch (e) { showFailure(e); }
}

let lastDevicesSig = "";
let devicesRefreshId = 0;
let lastAppliedRefreshId = 0;
let devicesPollId = null;

function startDevicesAutoPoll() {
  if (devicesPollId) return;
  async function poll() {
    try {
      if (document.hidden || document.getElementById("settings-view").classList.contains("hidden") ||
          !document.getElementById("tab-devices").classList.contains("active")) return;
      await refreshAll(true);
    } finally { devicesPollId = setTimeout(poll, 3000); }
  }
  devicesPollId = setTimeout(poll, 3000);
}

/* ==================== MAIN SETTINGS ==================== */
function isFiscalKind(kind) {
  return ["Atol5", "DreamkasPirit", "ShtrihM", "KktEmulator"].includes(kind);
}
function deviceKindLabel(kind) {
  return ({__proto__: null,
    Atol5: "Касса АТОЛ", ShtrihM: "Касса Штрих-М", DreamkasPirit: "Касса Дримкас",
    AtolOnline: "Облачная касса АТОЛ Онлайн", InpasSmartSale: "Банковский терминал INPAS",
    SberbankPilot: "Банковский терминал Сбербанк", Scale: "Весы", BarcodeScanner: "Сканер штрихкодов",
    KktEmulator: "Учебная касса", GateEmulator: "Учебный терминал"
  })[kind] || "Устройство";
}
function deviceHealth(health) {
  switch (health) {
    case "Online": return {label: "На связи", tone: "ok"};
    case "Degraded": return {label: "С замечаниями", tone: "warn"};
    case "Disabled": return {label: "Отключено", tone: ""};
    default: return {label: "Нет связи", tone: "err"};
  }
}
// «2 из 3 устройств на связи».
function devicesSummary(configs, snapshots) {
  if (!configs.length) return "Устройств пока нет";
  const online = configs.filter(c => snapshots.some(s => s.num_device === c.num_device && s.health === "Online")).length;
  const one = configs.length % 10 === 1 && configs.length % 100 !== 11;
  return `${online} из ${configs.length} ${one ? "устройства" : "устройств"} на связи`;
}
const openDeviceMenus = new Set();
function toggleDeviceMenu(num) {
  const open = !openDeviceMenus.has(num);
  if (open) openDeviceMenus.add(num); else openDeviceMenus.delete(num);
  document.getElementById("dev-more-" + num)?.classList.toggle("hidden", !open);
  document.getElementById("btn-more-" + num)?.setAttribute("aria-expanded", String(open));
}
function renderDeviceCard(cfg, snap, alerts = []) {
  const num = cfg.num_device;
  const state = snap ? snap.health : (cfg.enabled === false ? "Disabled" : "Offline");
  const health = deviceHealth(state);
  const fiscal = isFiscalKind(cfg.kind);
  const button = (cmd, text, cls = "") => `<button class="btn${cls}" onclick="quickCmd('${cmd}', ${num})">${text}</button>`;
  const [check, checkText] = fiscal ? ["GetDataKKT", "Состояние"]
    : cfg.kind === "Scale" ? ["GetWeight", "Взвесить"]
    : cfg.kind === "BarcodeScanner" ? ["ReadBarcode", "Считать штрихкод"]
    : ["DeviceTest", "Проверить связь"];
  const trouble = state === "Offline" || state === "Degraded";
  const restart = canRestartLink(cfg)
    ? `<button class="btn full" id="btn-restart-link-${num}" onclick="restartTerminalLink(${num})"${linkRestartState[num]?.running ? " disabled" : ""}>Перезапустить связь с терминалом</button>` : "";
  const error = snap?.last_error ? escSteps(snap.last_error) : "";
  const advice = `Проверьте питание и кабель, затем нажмите «${checkText}». Если не поможет, откройте диагностику.`;
  const notice = state === "Offline"
    ? `<div class="alert-bar error"><b>Устройство не отвечает</b>${error ? error + "<br>" : ""}${error.includes("Что сделать:") ? "" : advice}</div>`
    : error ? `<div class="alert-bar"><b>${state === "Degraded" ? "Устройство работает с замечаниями" : "Последнее замечание"}</b>${error}</div>` : "";
  const open = openDeviceMenus.has(num);
  const cardAlerts = alerts.filter(a => a.num_device === num && a.badge);
  const unitInfo = snap?.unit_info || {};
  // Штрих-М версию ФФД из кассы не читает — не показываем неподтверждённое значение.
  const ffd = fiscal && state === "Online" && cfg.kind !== "ShtrihM" && unitInfo.FFDVersion ? `ФФД ${unitInfo.FFDVersion}` : "";
  const firmware = unitInfo.FirmwareVersion && cardAlerts.some(a => a.kind === "firmware_outdated") ? `Прошивка ${unitInfo.FirmwareVersion}` : "";
  const about = [deviceKindLabel(cfg.kind), formatTransportLabel(cfg.transport), ffd, firmware].filter(Boolean).join(" · ");
  return `
    <article class="item-card">
      <div class="dev-head">
        <span class="badge info">№${num}</span>
        <div class="grow"><h3>${esc(cfg.name)}</h3><p class="meta" style="margin:0" title="${esc(JSON.stringify(cfg.transport || {}))}">${esc(about)}</p></div>
        <span class="badge ${health.tone}">${health.label}</span>
      </div>
      ${cardAlerts.length ? `<div class="badges">${cardAlerts.map(a => `<span class="badge warn">${esc(a.badge)}</span>`).join("")}</div>` : ""}
      ${notice}
      <div class="actions pair dev-actions">
        ${fiscal ? button("XReport", "X-отчёт", " ok") : ""}
        ${button(check, checkText, trouble && restart ? " full" : "")}
        ${fiscal ? `<button class="btn" onclick="closeShiftAndSettle(${num})">Закрыть смену</button>` : ""}
        ${trouble ? restart + `<button class="btn" onclick="openDiagnosticsTab()">Диагностика</button>` : ""}
        <button class="btn" id="btn-more-${num}" aria-expanded="${open}" aria-controls="dev-more-${num}" onclick="toggleDeviceMenu(${num})">Ещё <svg class="chev" viewBox="0 0 24 24" aria-hidden="true"><path d="M6 9l6 6 6-6"/></svg></button>
      </div>
      <div id="dev-more-${num}" class="actions pair dev-actions dev-more${open ? "" : " hidden"}">
        ${fiscal ? button("OfdReport", "Очередь ОФД") + button("OpenCashDrawer", "Денежный ящик") : ""}
        ${trouble ? "" : restart}
        <button class="btn" onclick="renameDevice(${num})">Переименовать</button>
        <button class="btn danger" onclick="removeDevice(${num})">Удалить…</button>
      </div>
      <div id="dev-res-${num}">${deviceCardResults[num] || ""}</div>
      <div id="dev-link-${num}"></div>
    </article>`;
}
async function refreshAll(quiet = false) {
  const refreshId = ++devicesRefreshId;
  let data, alData;
  try {
    [data, alData] = await Promise.all([apiJson("/api/devices", {cache:"no-store"}), apiJson("/api/alerts", {cache:"no-store"})]);
  } catch (e) {
    if (!quiet) showFailure(e);
    return;
  }
  // Запоздалый ответ фонового опроса не должен возвращать старый статус после команды.
  if (refreshId < lastAppliedRefreshId) return;
  lastAppliedRefreshId = refreshId;
  const sig = JSON.stringify({ c: data.configs || [], s: data.snapshots || [], a: alData.alerts || [] });
  if (quiet && sig === lastDevicesSig) return;
  lastDevicesSig = sig;
  const alerts = alData.alerts || [];
  document.getElementById("alerts-box").innerHTML = alerts.map(alertHtml).join("")
    + (alerts.some(a => a.title) ? `<p class="alert-more"><a href="https://openkkm.ru/roadmap" target="_blank" rel="noopener">Все требования к кассам в 2027 году ↗</a></p>` : "");

  currentDevices = data.configs || [];
  const snaps = data.snapshots || [];
  restartLinkSupported = data.restart_link_supported === true;

  // Auto-banner when any device reports a port lock ("Порт занят" / "Отказано в доступе")
  const hasPortConflict = snaps.some(s => {
    const err = (s.last_error || "").toLowerCase();
    return s.health === "Offline" && (err.includes("порт занят") || err.includes("отказано в доступе") || err.includes("access is denied"));
  });
  const bannerEl = document.getElementById("port-conflict-banner");
  if (bannerEl) {
    bannerEl.innerHTML = hasPortConflict
      ? `<div class="alert-bar error"><b>Устройство занято другой программой</b>OpenKKM поможет найти, какая программа мешает, и освободить порт.
           <div class="actions"><button class="btn primary" onclick="openDiagnosticsTab()">Найти и починить</button></div>
         </div>`
      : "";
  }

  document.getElementById("devices-summary").textContent = devicesSummary(currentDevices, snaps);
  const listEl = document.getElementById("devices-list");
  if (!currentDevices.length) {
    listEl.innerHTML = `
      <div class="callout"><b>Подключите первую кассу или терминал</b>
        <div>Включите устройство, соедините его с этим компьютером и нажмите «Найти оборудование». Если оно не найдётся, добавьте его вручную.</div>
        <div class="actions">
          <button class="btn primary" onclick="discoverNow()">Найти оборудование</button>
          <button class="btn" onclick="openWizard(1)">Открыть мастер настройки</button>
        </div>
      </div>`;
    return;
  }

  listEl.innerHTML = currentDevices.map(cfg => renderDeviceCard(cfg, snaps.find(s => s.num_device === cfg.num_device), alerts)).join("");
  currentDevices.forEach(cfg => renderLinkRestart(cfg.num_device));
}

// Перезапуск связи с банковским терминалом (Windows): служба DualConnector и USB-порт.
let restartLinkSupported = false;
const linkRestartState = {};
function canRestartLink(cfg) {
  return restartLinkSupported && cfg.enabled !== false && (cfg.kind === "InpasSmartSale" || cfg.kind === "SberbankPilot");
}
function renderLinkRestart(num) {
  const el = document.getElementById("dev-link-" + num);
  if (!el) return;
  el.textContent = "";
  const st = linkRestartState[num];
  if (!st) return;
  const card = document.createElement("div");
  card.className = "cmd-card" + (st.running ? "" : (st.ok ? " ok" : " err"));
  const head = document.createElement("div");
  head.className = "cmd-card-head";
  const title = document.createElement("div");
  title.className = "cmd-card-title";
  if (st.running) {
    const sp = document.createElement("span");
    sp.className = "spinner";
    title.appendChild(sp);
  }
  title.appendChild(document.createTextNode(st.running ? "Перезапуск связи с терминалом…" : (st.ok ? "Связь с терминалом восстановлена" : "Перезапуск связи: требуется внимание")));
  head.appendChild(title);
  if (!st.running) {
    const hide = document.createElement("button");
    hide.className = "btn sm";
    hide.textContent = "Скрыть";
    hide.onclick = () => { delete linkRestartState[num]; renderLinkRestart(num); };
    head.appendChild(hide);
  }
  card.appendChild(head);
  if (st.running) {
    const hint = document.createElement("div");
    hint.className = "meta";
    hint.textContent = "Ожидание подтверждения Windows: в окне UAC («Разрешить этому приложению вносить изменения») нажмите «Да» в течение 2 минут — позже перезапуск не выполнится. Терминалы, работающие через ту же службу DualConnector, на это время приостановлены. Не отключайте терминал до завершения.";
    card.appendChild(hint);
  }
  if (Array.isArray(st.steps) && st.steps.length) {
    const list = document.createElement("ul");
    list.style.margin = "6px 0";
    list.style.paddingLeft = "18px";
    for (const step of st.steps) {
      const li = document.createElement("li");
      li.textContent = String(step.name || "") + " — " + (step.ok ? "успешно" : "ошибка") + (step.result ? ": " + String(step.result) : "");
      if (!step.ok) li.style.color = "var(--err)";
      list.appendChild(li);
    }
    card.appendChild(list);
  }
  if (st.message) {
    const msg = document.createElement("div");
    msg.className = "meta";
    msg.style.whiteSpace = "pre-line";
    msg.textContent = String(st.message);
    card.appendChild(msg);
  }
  el.appendChild(card);
}
async function restartTerminalLink(num) {
  if (linkRestartState[num] && linkRestartState[num].running) return;
  if (!confirm("Перезапустить связь с терминалом №" + num + "?\n\nOpenKKM закроет соединение с терминалом, перезапустит службу DualConnector и USB-порт терминала (нужны права администратора), затем проверит связь. Окно UAC нужно подтвердить в течение 2 минут. На время перезапуска службы приостанавливаются все терминалы, работающие через неё. Не запускайте во время оплаты.")) return;
  linkRestartState[num] = { running: true };
  const btn = document.getElementById("btn-restart-link-" + num);
  if (btn) btn.disabled = true;
  renderLinkRestart(num);
  try {
    const r = await apiFetch("/api/devices/" + encodeURIComponent(num) + "/restart-link", { method: "POST" });
    const data = await r.json();
    linkRestartState[num] = { running: false, ok: data.ok === true, steps: data.steps || [], message: data.message || "" };
    toast(data.ok ? "Связь с терминалом восстановлена" : "Связь с терминалом не восстановлена");
  } catch (e) {
    linkRestartState[num] = { running: false, ok: false, steps: [], message: e.message };
    showFailure(e);
  } finally {
    const b = document.getElementById("btn-restart-link-" + num);
    if (b) b.disabled = false;
    renderLinkRestart(num);
    refreshAll(true);
  }
}

const deviceCardResults = {};
function clearDeviceCardResult(num) {
  delete deviceCardResults[num];
  const el = document.getElementById("dev-res-" + num);
  if (el) el.innerHTML = "";
}
function formatTransportLabel(tr) {
  switch (tr?.type) {
    case "usbauto": return "подключение по USB";
    case "dualconnector_dll": return "через программу INPAS";
    case "http": return "через службу DualConnector, " + (tr.url || "127.0.0.1:9015").replace(/^https?:\/\//i, "");
    case "serial": return "порт " + (tr.port || "COM");
    case "tcp": return "по сети, " + (tr.host || "") + ":" + (tr.port || "");
    default: return "";
  }
}
function fmtTransDate(raw) {
  const s = String(raw || "").trim();
  if (/^\d{14}$/.test(s)) {
    return `${s.slice(6,8)}.${s.slice(4,6)}.${s.slice(0,4)} ${s.slice(8,10)}:${s.slice(10,12)}:${s.slice(12,14)}`;
  }
  return s;
}
function renderParsedCommandResult(cmd, data, ms, closeOnClick) {
  const {ok,pending,unknown,label,tone} = commandState(data);
  const title = commandTitle(cmd || (data && data.Command)) || "Ответ команды";
  const badge = `<span class="badge ${tone}">${esc(label)}</span>`;
  const msBadge = typeof ms === "number" ? `<span class="meta">${ms} мс</span>` : "";
  const closeBtn = closeOnClick ? `<button class="btn sm" onclick="${closeOnClick}">Скрыть</button>` : "";

  const kv = [];
  const pushKv = (label, val, cls = "") => {
    if (val === undefined || val === null || val === "") return;
    kv.push(`<div class="kv-item"><div class="kv-label">${esc(label)}</div><div class="kv-val"${cls ? ` style="color:var(--${cls})"` : ""}>${esc(val)}</div></div>`);
  };

  let bodyHtml = commandNotice(data);
  if (!ok && !pending && !unknown && data && (data.Error || data.Message)) {
    bodyHtml += refusedCheckHtml(data) || `<div class="alert-bar error" style="margin:0;">${escSteps(data.Error || data.Message)}</div>`;
  }

  const info = data && data.Info;
  if (info && typeof info === "object") {
    const sessMap = { 0: "Неизвестно (не удалось прочитать)", 1: "Закрыта", 2: "Открыта", 3: "Истекла (>24ч — закройте смену!)" };
    const sessTxt = sessMap[info.SessionState] || (info.SessionState != null ? String(info.SessionState) : "");
    const sessCls = info.SessionState === 2 ? "ok" : (info.SessionState === 3 ? "err" : "");
    pushKv("Смена", sessTxt + (data.SessionNumber ? ` (№${data.SessionNumber})` : ""), sessCls);
    const ofdCnt = Number(info.OFD_NumErrorDoc || 0);
    pushKv(
      "Очередь ОФД",
      ofdCnt === 0 ? "0 — все документы отправлены" : `${ofdCnt} не отправлено` + (info.OFD_DateErrorDoc ? ` (с ${info.OFD_DateErrorDoc})` : ""),
      ofdCnt === 0 ? "ok" : "warn"
    );
    if (data.CheckNumber) pushKv("Последний ФД", "#" + data.CheckNumber);
    if (info.FN_DateEnd) pushKv("Срок ФН до", info.FN_DateEnd);
    if (info.FN_MemOverflowl === true) pushKv("Память ФН", "Переполнена!", "err");
    else if (info.FN_IsFiscal === true) pushKv("ФН", "Фискализирован", "ok");
    if (typeof info.PaperOver === "boolean") pushKv("Чековая лента", info.PaperOver ? "Закончилась!" : "В порядке", info.PaperOver ? "err" : "ok");
    if (info.KktNumber) pushKv("Зав. № ККТ", info.KktNumber);
    if (info.FnNumber) pushKv("№ ФН", info.FnNumber);
    if (info.InnOrganization) pushKv("ИНН", info.InnOrganization);
    if (info.FFDVersion) pushKv("ФФД", info.FFDVersion);
    if (info.FirmwareVersion) pushKv("Прошивка", info.FirmwareVersion);
  } else if (data) {
    if (data.TerminalID) pushKv("TerminalID", data.TerminalID);
    if (data.TransDate) pushKv("Время банка", fmtTransDate(data.TransDate));
    if (data.SessionNumber) pushKv("Смена", "№" + data.SessionNumber);
    if (data.CheckNumber) pushKv("Номер ФД", "#" + data.CheckNumber);
    if (data.RRNCode) pushKv("RRN", data.RRNCode);
    if (data.AuthorizationCode) pushKv("Код авторизации", data.AuthorizationCode);
    if (data.CardNumber) pushKv("Карта", data.CardNumber);
    if (data.Amount != null && data.Amount !== 0) pushKv("Сумма", data.Amount + " ₽");
    if (data.Weight != null) pushKv("Вес", data.Weight + " кг");
    if (data.BarCode) pushKv("Штрихкод", data.BarCode);
    if (Array.isArray(data.ListUnit)) pushKv("Устройств", String(data.ListUnit.length));
    if (ok && data.Message) pushKv("Сообщение", data.Message, "ok");
  }

  if (kv.length) {
    bodyHtml += `<div class="kv-grid">${kv.join("")}</div>`;
  } else if (ok) {
    const fallbackOk = {
      XReport: "X-отчёт отправлен на печать (смена остаётся открытой).",
      OfdReport: "Отчёт о состоянии расчётов и очереди ОФД отправлен на печать.",
      OpenCashDrawer: "Команда на открытие денежного ящика выполнена.",
      DeviceTest: "Связь с банковским терминалом подтверждена."
    }[cmd] || "Команда выполнена успешно.";
    bodyHtml += `<div class="meta success">${esc(fallbackOk)}</div>`;
  }

  if (data && data.Slip && String(data.Slip).trim()) {
    const cleanSlip = String(data.Slip).replace(/~+$/g, "").trim();
    bodyHtml += `<div><div class="kv-label" style="margin-bottom:4px;">Слип терминала</div><pre class="slip-box">${esc(cleanSlip)}</pre></div>`;
  }

  const rawJson = JSON.stringify(data, null, 2);
  return `
    <div class="cmd-card ${tone}">
      <div class="cmd-card-head">
        <div class="cmd-card-title">${esc(title)} ${badge} ${msBadge}</div>
        ${closeBtn}
      </div>
      ${bodyHtml}
      <details>
        <summary class="technical">Подробности для поддержки</summary>
        <pre class="out" style="margin-top:6px;max-height:260px;">${esc(rawJson)}</pre>
      </details>
    </div>`;
}
// Название команды для кассира; незнакомая команда показывается как есть.
function commandTitle(cmd) {
  return ({__proto__: null,
    GetDataKKT: "Состояние кассы",
    XReport: "X-отчёт",
    OfdReport: "Очередь ОФД",
    OpenCashDrawer: "Денежный ящик",
    CloseShiftWithSettlement: "Закрытие смены и сверка итогов",
    CloseShift: "Закрытие смены",
    OpenShift: "Открытие смены",
    DeviceTest: "Проверка связи",
    Settlement: "Сверка итогов терминала",
    PayByPaymentCard: "Оплата картой",
    GetWeight: "Взвешивание",
    ReadBarcode: "Считывание штрихкода",
    GetGoodCodeData: "Проверка кода маркировки",
    List: "Список устройств"
  })[cmd] || cmd;
}

function toggleAddDeviceForm() {
  document.getElementById("add-device-form").classList.toggle("hidden");
  onNewDevKindChange();
}
// Показываем только поля, нужные выбранному оборудованию.
function onNewDevKindChange() {
  const kind = document.getElementById("new-dev-kind").value;
  const [placeholder, hint] = ({__proto__: null,
    Atol5: ["Пусто для USB", "Для USB оставьте поле пустым. Иначе укажите порт (COM4) или адрес кассы в сети (192.168.1.50:7778)."],
    ShtrihM: ["COM4", "Порт кассы (COM4) или её адрес в сети (192.168.1.50:7778)."],
    DreamkasPirit: ["COM4", "Порт кассы (COM4) или её адрес в сети с портом."],
    InpasSmartSale: ["Пусто, если стоит программа INPAS", "Если банк установил DualConnector, оставьте поле пустым. Иначе укажите порт (COM6), адрес терминала (192.168.1.50:5555) или адрес службы (http://127.0.0.1:9015)."],
    Scale: ["COM5", "Порт весов (COM5) или их адрес в сети (192.168.1.60:5001)."],
    BarcodeScanner: ["COM7", "Порт сканера, например COM7."]
  })[kind] || ["", ""];
  document.getElementById("new-dev-conn").placeholder = placeholder;
  document.getElementById("new-dev-conn-hint").textContent = hint;
  document.getElementById("new-dev-conn-field").classList.toggle("hidden", kind === "SberbankPilot");
  document.getElementById("new-dev-extra-field").classList.toggle("hidden", kind !== "SberbankPilot");
  document.getElementById("new-dev-scale-field").classList.toggle("hidden", kind !== "Scale");
}
async function addManualDevice() {
  try {
    const kind = document.getElementById("new-dev-kind").value;
    const name = document.getElementById("new-dev-name").value.trim() || deviceKindLabel(kind);
    const conn = document.getElementById("new-dev-conn").value.trim();
    const extra = document.getElementById("new-dev-extra").value.trim();
    if (!conn && !["Atol5", "InpasSmartSale", "SberbankPilot"].includes(kind)) {
      toast("Укажите порт или адрес подключения");
      document.getElementById("new-dev-conn").focus();
      return;
    }

    let transport = { type: "usbauto" };
    if (kind === "SberbankPilot") {
      transport = { type: "virtual" };
    } else if (kind === "InpasSmartSale" && (!conn || /\.dll$/i.test(conn))) {
      transport = { type: "dualconnector_dll", dll_path: conn || null, timeout_ms: 60000 };
    } else if (/^https?:\/\//i.test(conn)) {
      transport = { type: "http", url: conn, timeout_ms: 60000 };
    } else if (conn.includes(":")) {
      const [host, portStr] = conn.split(":");
      transport = { type: "tcp", host: host.trim(), port: Number(portStr) || 5555, timeout_ms: 5000 };
    } else if (conn) {
      transport = { type: "serial", port: conn, baud_rate: kind === "DreamkasPirit" ? 57600 : kind === "Scale" || kind === "BarcodeScanner" ? 9600 : 115200, timeout_ms: 5000 };
    }

    const maxNum = currentDevices.reduce((m, d) => Math.max(m, d.num_device || 0), 0);
    const cfg = {
      num_device: maxNum + 1,
      id_device: "manual-" + Date.now(),
      name,
      kind,
      enabled: true,
      auto_managed: false,
      transport
    };
    if (kind === "SberbankPilot" && extra) cfg.sberbank = { pilot_library_path: extra };
    if (kind === "Scale") cfg.scale = { protocol: document.getElementById("new-dev-scale").value, password: 30 };

    const d = await (await apiFetch("/api/devices", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(cfg)
    })).json();
    if (d.ok) {
      toast("Устройство добавлено: " + name);
      document.getElementById("add-device-form").classList.add("hidden");
      refreshAll();
    } else {
      toast("Ошибка: " + (d.error || ""));
    }
  } catch (e) { showFailure(e); }
}

async function renameDevice(num) {
  try {
    const cfg = currentDevices.find(d => d.num_device === num);
    if (!cfg) return;
    const name = (window.prompt("Новое название устройства №" + num, cfg.name) || "").trim();
    if (!name || name === cfg.name) return;
    await apiJson("/api/devices", { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({...cfg, name}) });
    toast("Название сохранено");
    refreshAll();
  } catch (e) { showFailure(e); }
}
async function removeDevice(num) {
  const name = currentDevices.find(d => d.num_device === num)?.name || "";
  if (!window.confirm(`Удалить «${name}» (№${num}) из OpenKKM?\n\nКассовая программа больше не сможет работать с этим устройством, пока вы не добавите его снова.`)) return;
  try {
    await apiJson("/api/devices/" + num, { method: "DELETE" });
    openDeviceMenus.delete(num);
    toast("Устройство №" + num + " удалено");
    refreshAll();
  } catch (e) { showFailure(e); }
}
async function closeShiftAndSettle(num) {
  if (!confirm("Закрыть кассовую смену (Z-отчёт) и выполнить сверку итогов на банковском терминале?")) return;
  await quickCmd("CloseShiftWithSettlement", num);
}
async function quickCmd(cmd, num) {
  const resEl = document.getElementById("dev-res-" + num);
  const setLoading = (txt) => {
    const html = `<div class="cmd-card"><div class="cmd-card-title"><span class="spinner"></span>${esc(txt)}</div></div>`;
    deviceCardResults[num] = html;
    if (resEl) resEl.innerHTML = html;
  };
  try {
    const body = { Command: cmd, NumDevice: num };
    if (cmd !== "GetDataKKT") body.IdCommand = "ui-" + cmd.toLowerCase() + "-" + Date.now();
    if (cmd === "DeviceTest") body.Timeout = 45;
    const t0 = performance.now();
    const title = commandTitle(cmd);
    setLoading(`${title}: выполняется…`);
    const data = await executeWithPoll(body, (sec) => {
      setLoading(`${title}: ждём ответа (${sec} сек)`);
    });
    const ms = Math.round(performance.now() - t0);
    const html = renderParsedCommandResult(cmd, data, ms, `clearDeviceCardResult(${num})`);
    deviceCardResults[num] = html;
    const targetEl = document.getElementById("dev-res-" + num);
    if (targetEl) targetEl.innerHTML = html;
    toast(`${title}: ${commandState(data).label.toLowerCase()}`);
  } catch (e) {
    const errHtml = `<div class="cmd-card err"><div class="cmd-card-head"><div class="cmd-card-title">${esc(commandTitle(cmd))} <span class="badge err">Ошибка</span></div><button class="btn sm" onclick="clearDeviceCardResult(${num})">Скрыть</button></div><div class="alert-bar error" style="margin:0;">${esc(e.message)}</div></div>`;
    deviceCardResults[num] = errHtml;
    const targetEl = document.getElementById("dev-res-" + num);
    if (targetEl) targetEl.innerHTML = errHtml;
    showFailure(e);
  }
  await refreshAll();
}
async function discoverNow() {
  const btn = document.getElementById("btn-discover");
  btn.disabled = true;
  try {
    const data = await (await apiFetch("/api/discover", { method: "POST" })).json();
    const found = (data.discovered || []).length;
    toast(found ? "Найдено устройств: " + found : "Новых устройств нет. Проверьте питание и кабель или добавьте устройство вручную");
    refreshAll();
  } catch (e) { showFailure(e); }
  finally { btn.disabled = false; }
}
function openDiagnosticsTab() {
  const btn = document.querySelector('[data-tab="diagnostics"]');
  switchTab("diagnostics", btn);
}

let diagnosticsBusy = false;
let lastDiagnosticsReport = null;
function setDiagnosticsBusy(busy) {
  diagnosticsBusy = busy;
  document.getElementById("btn-diag-scan").disabled = busy;
  document.getElementById("btn-diag-fix-all").disabled = busy || !(lastDiagnosticsReport?.fixable_count > 0);
  document.querySelectorAll("#diag-checks-list button").forEach(btn => { btn.disabled = busy; });
}
function renderDiagnosticsReport(report) {
  const sumEl = document.getElementById("diag-summary-box");
  const listEl = document.getElementById("diag-checks-list");
  if (!report) return;
  lastDiagnosticsReport = report;

  const calloutCls = report.overall === "ok" ? "callout ok" : (report.overall === "warn" ? "callout warn" : "alert-bar error");
  sumEl.innerHTML = `<div class="${calloutCls}" style="margin:0;"><b>${esc(report.summary)}</b></div>`;
  const checks = report.checks || [];
  listEl.innerHTML = checks.map((c, i) => {
    const bCls = c.severity === "info" ? "info" : c.severity === "ok" ? "ok" : (c.severity === "warn" ? "warn" : "err");
    const bTxt = c.severity === "info" ? "Информация" : c.severity === "ok" ? "В порядке" : (c.severity === "warn" ? "Внимание" : "Конфликт");
    const fixBtn = c.fix
      ? `<button class="btn warn sm" onclick="runReportedFix(${i})">${esc(c.fix.label)}</button>${c.fix.needs_admin ? `<span class="meta">Windows спросит разрешение, нажмите «Да»</span>` : ""}`
      : "";
    return `
      <div class="item-card">
        <div class="item-row">
          <div class="item-title">${esc(c.title)}</div>
          <span class="badge ${bCls}">${bTxt}</span>
        </div>
        <div class="meta">${esc(c.details)}</div>
        <div class="meta">${esc(c.recommendation)}</div>
        ${fixBtn ? `<div class="actions">${fixBtn}</div>` : ""}
      </div>`;
  }).join("");
}

function fixAllProblems() {
  if (!window.confirm("Исправить все найденные проблемы?\n\nOpenKKM может остановить мешающие программы и службы. Завершите текущие оплаты и чеки.")) return;
  runDiagnosticFix("fix_all", null);
}
function runReportedFix(index) {
  const fix = lastDiagnosticsReport?.checks?.[index]?.fix;
  if (!fix) return;
  // Остановка чужой программы — только после явного подтверждения.
  if (fix.confirm && !window.confirm(fix.confirm)) return;
  runDiagnosticFix(fix.action, fix.target || null);
}
async function loadDiagnosticsPanel() {
  if (diagnosticsBusy) return;
  setDiagnosticsBusy(true);
  const listEl = document.getElementById("diag-checks-list");
  if (listEl) listEl.innerHTML = `<div class="meta"><span class="spinner"></span>Проверяем программы, службы и порты. Обычно это занимает до 30 секунд…</div>`;
  try {
    const report = await apiJson("/api/diagnostics", { cache: "no-store", signal: AbortSignal.timeout(35000) });
    renderDiagnosticsReport(report);
  } catch (e) {
    listEl.innerHTML = `<div class="alert-bar error"><b>Проверка не удалась</b>${esc(sentence(e.message))} Нажмите «Проверить снова».</div>`;
  } finally {
    setDiagnosticsBusy(false);
  }
}

async function runDiagnosticFix(action, target) {
  if (diagnosticsBusy) return;
  setDiagnosticsBusy(true);
  const resEl = document.getElementById("diag-last-result");
  let timer;
  if (resEl) {
    resEl.classList.remove("hidden");
    resEl.innerHTML = `<div class="callout" style="margin:0;"><span class="spinner"></span>Выполняем починку… Если Windows спросит «Разрешить этому приложению вносить изменения?», нажмите «Да».</div>`;
  }
  try {
    const ac = new AbortController();
    timer = setTimeout(() => ac.abort(), 35000);
    const resp = await apiFetch("/api/diagnostics/fix", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ action, target }),
      signal: ac.signal
    });
    const data = await resp.json();
    if (resEl) {
      const boxCls = data.ok ? "callout ok" : "alert-bar error";
      const lines = (data.steps || []).map(s => `<div>• ${esc(s)}</div>`).join("");
      resEl.innerHTML = `<div class="${boxCls}" style="margin:0;"><b>${data.ok ? "Починка выполнена" : "Починка завершена с замечаниями"}</b>${lines || `<div>${esc(data.message || "")}</div>`}</div>`;
    }
    if (data.report) renderDiagnosticsReport(data.report);
    toast(data.ok ? "Починка выполнена!" : (data.message || "Не всё удалось починить"));
    refreshAll();
  } catch (e) {
    if (resEl) resEl.innerHTML = `<div class="alert-bar error" style="margin:0;">${e && e.name === "AbortError" ? "Истекло время ожидания ответа (35 сек). Нажмите «Проверить снова»." : ("Ошибка починки: " + esc(e))}</div>`;
  } finally {
    clearTimeout(timer);
    setDiagnosticsBusy(false);
  }
}

async function loadDriversPanel() {
  try {
    const data = await (await apiFetch("/api/drivers")).json();
    document.getElementById("drivers-panel").innerHTML = renderDriversHtml(data);
    const ports = data.usb_ports || [];
    document.getElementById("usb-ports-panel").innerHTML = ports.length
      ? ports.map(p => `• <code>${esc(p.port_name)}</code> — ${esc(p.vendor_guess)} ${p.vid ? `(VID ${esc(p.vid)} PID ${esc(p.pid || "")})` : ""} ${p.product ? esc(p.product) : ""}`).join("<br>")
      : "Портов не видно. Если касса или терминал подключены по USB, проверьте кабель и нажмите «Проверить снова».";
  } catch (e) { showFailure(e); }
}
const permitSwitches = ["pr-enabled", "pr-sandbox", "pr-lmchz-en"];
function rememberPermitSwitches() {
  for (const id of permitSwitches) {
    const cb = document.getElementById(id);
    cb.defaultChecked = cb.checked;
  }
}
let savedPermit;
function syncPermitUi() {
  document.getElementById("marking-fields").classList.toggle("hidden", !document.getElementById("pr-enabled").checked);
  document.getElementById("lmchz-fields").classList.toggle("hidden", !document.getElementById("pr-lmchz-en").checked);
}
// Выключение сохраняется сразу; ключ и адреса отправляются как есть, чтобы сервер их не стёр.
async function togglePermitRegim() {
  const cb = document.getElementById("pr-enabled");
  syncPermitUi();
  if (cb.checked) { toast("Укажите ключ и нажмите «Сохранить»"); return; }
  if (!savedPermit?.enabled) return;
  cb.disabled = true;
  try {
    const config = { ...savedPermit, enabled: false };
    await apiJson("/api/permit-regim", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(config)
    });
    savedPermit = config;
    cb.defaultChecked = false;
    toast("Проверка кодов маркировки выключена");
  } catch (e) {
    cb.checked = true;
    syncPermitUi();
    showFailure(e);
  } finally { cb.disabled = false; }
}
async function loadPermitRegim() {
  try {
    const data = await (await apiFetch("/api/permit-regim")).json();
    const c = data.config || {};
    savedPermit = c;
    document.getElementById("pr-enabled").checked = !!c.enabled;
    document.getElementById("pr-sandbox").checked = !!c.sandbox;
    document.getElementById("pr-key").value = c.api_key || "";
    document.getElementById("pr-lm").value = c.local_module_url || "";
    const lmEn = document.getElementById("pr-lmchz-en");
    if (lmEn) lmEn.checked = c.lm_chz_enabled !== false;
    const lmUrl = document.getElementById("pr-lmchz-url");
    if (lmUrl) lmUrl.value = c.lm_chz_url || "http://127.0.0.1:5995";
    const lmUser = document.getElementById("pr-lmchz-user");
    if (lmUser) lmUser.value = c.lm_chz_user || "admin";
    const lmPass = document.getElementById("pr-lmchz-pass");
    if (lmPass) lmPass.value = c.lm_chz_password || "";
    rememberPermitSwitches();
    syncPermitUi();
  } catch (e) { showFailure(e); }
}
async function savePermitRegim() {
  try {
    const config = {
      enabled: document.getElementById("pr-enabled").checked,
      sandbox: document.getElementById("pr-sandbox").checked,
      api_key: document.getElementById("pr-key").value,
      local_module_url: document.getElementById("pr-lm").value,
      lm_chz_enabled: document.getElementById("pr-lmchz-en").checked,
      lm_chz_url: document.getElementById("pr-lmchz-url").value,
      lm_chz_user: document.getElementById("pr-lmchz-user").value,
      lm_chz_password: document.getElementById("pr-lmchz-pass").value
    };
    await apiJson("/api/permit-regim", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(config)
    });
    savedPermit = { ...savedPermit, ...config };
    rememberPermitSwitches();
    toast("Настройки Честного ЗНАКа сохранены");
    return true;
  } catch (e) {
    for (const id of permitSwitches) {
      const cb = document.getElementById(id);
      cb.checked = cb.defaultChecked;
    }
    syncPermitUi();
    showFailure(e);
    return false;
  }
}
async function initLmChzNow() {
  try {
    if (!await savePermitRegim()) return;
    const r = await apiFetch("/api/permit-regim/init-lm", { method: "POST" });
    const d = await r.json();
    toast(d.ok ? (d.message || "Локальный модуль ЧЗ инициализирован") : ("Ошибка ЛМ ЧЗ: " + (d.error || "")));
  } catch (e) { showFailure(e); }
}
async function loadBrowsersPanel() {
  try {
    const st = await (await apiFetch("/api/browsers")).json();
    document.getElementById("browsers-panel").innerHTML = renderBrowsersHtml(st);
  } catch (e) { showFailure(e); }
}
let tlsRequest = 0;
let tlsInstalling = false;
let wizardHttpsPort = 5894;

function setTlsUiState(installed, message, port) {
  wizardHttpsPort = port;
  document.getElementById("tls-port-label").textContent = String(port);
  const badge = document.getElementById("tls-badge");
  badge.textContent = "✓ Готово";
  badge.className = installed ? "badge ok" : "badge hidden";
  const btn = document.getElementById("btn-install-tls");
  btn.textContent = installed ? "Переустановить сертификат" : "Установить HTTPS-сертификат";
  btn.className = installed ? "btn" : "btn ok";
  const status = document.getElementById("wiz-tls-status");
  status.className = installed ? "success" : "";
  const text = installed
    ? "Доверенный HTTPS-сертификат уже установлен (порт " + port + ")"
    : "Сертификат ещё не установлен — веб-кассы по HTTPS могут не видеть OpenKKM";
  const detail = message ? text + ". " + message : text;
  status.textContent = (installed ? "✓ Готово. " : "") + detail;
  document.getElementById("tls-status-text").textContent = detail;
  document.getElementById("wiz-install-tls").classList.toggle("hidden", installed);
  document.getElementById("wiz-tls-hint").classList.toggle("hidden", installed);
}

async function loadSecurityPanel(inWizard = false) {
  const request = ++tlsRequest;
  const btn = document.getElementById("wiz-install-tls");
  btn.disabled = true;
  try {
    const d = await apiJson("/api/security", {cache:"no-store"});
    if (request !== tlsRequest || tlsInstalling) return;
    if (!inWizard) {
      document.getElementById("sec-user").value = d.auth_user || "";
      document.getElementById("sec-pass").value = d.has_password ? "••••••••" : "";
      document.getElementById("sec-origins").value = (d.allowed_origins || []).join("\n");
      document.getElementById("sec-https-port").value = d.https_port || "";
    }
    const installed = Boolean(d.https_port && d.trusted_installed);
    const note = d.tls_cert_path && !installed
      ? (d.https_port ? "Доверие к сертификату не подтверждено." : "HTTPS отключён.") : "";
    setTlsUiState(installed, note, d.https_port || 5894);
    btn.disabled = false;
  } catch (e) {
    if (request !== tlsRequest) return;
    const status = document.getElementById("wiz-tls-status");
    status.className = "";
    status.textContent = "Не удалось проверить сертификат. Откройте шаг ещё раз для повторной проверки.";
    showFailure(e);
  }
}
async function saveSecurity() {
  try {
    const portVal = document.getElementById("sec-https-port").value.trim();
    const origins = document.getElementById("sec-origins").value.split(/\r?\n/).map(s => s.trim()).filter(Boolean);
    const d = await (await apiFetch("/api/security", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({
        auth_user: document.getElementById("sec-user").value,
        auth_password: document.getElementById("sec-pass").value,
        allowed_origins: origins,
        https_port: portVal ? Number(portVal) : null
      })
    })).json();
    toast(d.ok ? "Настройки безопасности сохранены" : ("Ошибка: " + d.error));
  } catch (e) { showFailure(e); }
}
async function installTrustedHttps(inWizard = false) {
  if (tlsInstalling) return;
  tlsInstalling = true;
  ++tlsRequest;
  const field = document.getElementById("sec-https-port");
  const port = inWizard ? wizardHttpsPort : Number(field.value || 5894);
  const buttons = ["btn-install-tls", "wiz-install-tls"].map(id => document.getElementById(id));
  for (const btn of buttons) {
    btn.disabled = true;
    btn.textContent = "Установка сертификата…";
  }
  try {
    const {result} = await apiJson("/api/tls/install-cert", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ https_port: port })
    });
    if (!result) throw new Error("Сервер не подтвердил установку сертификата");
    field.value = result.https_port;
    setTlsUiState(result.trusted_installed, result.message, result.https_port);
    toast(result.trusted_installed ? "HTTPS-сертификат установлен" : "Доверие к сертификату не подтверждено");
  } catch (e) {
    setTlsUiState(false, "Ошибка установки. " + e.message, port);
    showFailure(e);
  } finally {
    tlsInstalling = false;
    ++tlsRequest;
    buttons[1].textContent = "Установить HTTPS-сертификат";
    for (const btn of buttons) btn.disabled = false;
  }
}
// --- Мониторинг парка (FLT-01): GET/POST /api/fleet, POST /api/fleet/test ---
function fmtFleetTime(raw) {
  if (!raw) return "";
  const d = new Date(raw);
  if (isNaN(d.getTime())) return String(raw);
  const p = n => String(n).padStart(2, "0");
  return `${p(d.getDate())}.${p(d.getMonth() + 1)}.${d.getFullYear()} ${p(d.getHours())}:${p(d.getMinutes())}:${p(d.getSeconds())}`;
}
// Строки состояния: [подпись, значение, тон] (тон: ok | warn | err | "").
function fleetStatusLines(st) {
  if (!st || !st.enabled) {
    return [["Состояние", "Выключен — состояние точки никуда не отправляется", ""]];
  }
  const lines = [];
  if (st.config_error) lines.push(["Состояние", "Ошибка настроек: " + st.config_error, "err"]);
  else if (st.active) lines.push(["Состояние", "Включён", "ok"]);
  else lines.push(["Состояние", "Включён, отправка не запущена", "warn"]);
  lines.push(["Сервер парка", st.server || "не задан", ""]);
  lines.push(["Точка", st.point_id || "не задана", ""]);
  lines.push(["Токен", st.token_set ? "задан" : "не задан", st.token_set ? "" : "warn"]);
  lines.push(["Последний успешный «пульс»", st.last_success_at ? fmtFleetTime(st.last_success_at) : "ещё не было", ""]);
  if (st.last_error) {
    const n = st.consecutive_failures > 1 ? ` (неудач подряд: ${st.consecutive_failures})` : "";
    lines.push(["Последняя ошибка", st.last_error + n, "err"]);
  }
  const win = st.respect_update_window === false
    ? "не соблюдается" + (st.update_window ? ` (сервер парка задал ${st.update_window})` : "")
    : (st.autoupdate_window || "без ограничений");
  lines.push(["Окно автоустановки обновлений", win, ""]);
  if (st.autoupdate_deferred) lines.push(["Автообновление", "отложено до окна обновлений", "warn"]);
  return lines;
}
// Поля дополнительной функции видны, только когда она включена; отметка показывает сохранённое состояние.
function setFeatureUi(id, on, saved) {
  const fields = document.getElementById(id + "-fields");
  if (fields) fields.classList[on ? "remove" : "add"]("hidden");
  const badge = document.getElementById(id + "-badge");
  if (!badge) return;
  badge.textContent = on !== saved ? "Не сохранено" : on ? "Включено" : "Выключено";
  badge.className = "badge" + (on !== saved ? " warn" : on ? " ok" : "");
}
let lastFleetStatus;
function renderFleetStatus(st, fillForm = true) {
  lastFleetStatus = st;
  setFeatureUi("fleet", !!st?.enabled, !!st?.enabled);
  const box = document.getElementById("fleet-status");
  if (box) {
    box.innerHTML = fleetStatusLines(st).map(([k, v, tone]) =>
      `<div><span>${esc(k)}:</span> ${tone ? `<span class="badge ${tone}">${esc(v)}</span>` : `<b>${esc(v)}</b>`}</div>`).join("");
  }
  if (!fillForm || !st) return;
  const set = (id, prop, v) => { const el = document.getElementById(id); if (el) el[prop] = v; };
  set("fleet-enabled", "checked", !!st.enabled);
  set("fleet-server-url", "value", st.server || "");
  set("fleet-point-id", "value", st.point_id || "");
  set("fleet-token", "value", "");
  set("fleet-token", "placeholder", st.token_set ? "Задан — оставьте пустым, чтобы не менять" : "Не задан");
  set("fleet-interval", "value", st.interval_secs || 300);
  set("fleet-respect-window", "checked", st.respect_update_window !== false);
  set("fleet-send-serial", "checked", !!st.send_serial_number);
  set("fleet-insecure", "checked", !!st.allow_insecure_http);
  fleetServerChanged();
}
// Сохранённый токен уходит только на прежний сервер: при смене адреса его нужно ввести
// заново (сервер без нового токена изменение не примет).
function fleetServerNeedsToken() {
  const st = lastFleetStatus;
  if (!st || !st.token_set) return false;
  const norm = u => String(u || "").trim().replace(/\/+$/, "").toLowerCase();
  const typed = norm(document.getElementById("fleet-server-url")?.value);
  const saved = norm(st.server);
  return typed !== saved && !typed.startsWith(saved + "/");
}
function fleetServerChanged() {
  const need = fleetServerNeedsToken();
  const hint = document.getElementById("fleet-token-hint");
  if (hint) hint.classList[need ? "remove" : "add"]("hidden");
  const token = document.getElementById("fleet-token");
  if (token && lastFleetStatus) {
    token.placeholder = need ? "Введите токен заново — адрес сервера изменён"
      : (lastFleetStatus.token_set ? "Задан — оставьте пустым, чтобы не менять" : "Не задан");
  }
}
// Значения формы. Пустой токен не отправляется: сервер сохраняет действующий.
function fleetFormBody() {
  const val = id => String(document.getElementById(id)?.value ?? "").trim();
  const on = id => !!document.getElementById(id)?.checked;
  const body = {
    enabled: on("fleet-enabled"),
    server_url: val("fleet-server-url"),
    point_id: val("fleet-point-id"),
    send_serial_number: on("fleet-send-serial"),
    respect_update_window: on("fleet-respect-window"),
    allow_insecure_http: on("fleet-insecure")
  };
  const interval = parseInt(val("fleet-interval"), 10);
  if (Number.isFinite(interval)) body.interval_secs = interval;
  const token = val("fleet-token");
  if (token) body.token = token;
  return body;
}
async function loadFleetPanel() {
  try {
    renderFleetStatus(await apiJson("/api/fleet", {cache: "no-store"}));
  } catch (e) {
    const box = document.getElementById("fleet-status");
    if (box) box.textContent = "Не удалось получить состояние мониторинга парка: " + e.message;
    const badge = document.getElementById("fleet-badge");
    badge.textContent = "Нет данных";
    badge.className = "badge warn";
  }
}
let fleetBusy = false;
// Включение открывает поля и ждёт «Сохранить»; выключение сохраняется сразу, остальные настройки остаются.
async function toggleFleet(cb) {
  const saved = !!lastFleetStatus?.enabled;
  if (cb.checked || !saved) { setFeatureUi("fleet", cb.checked, saved); return; }
  if (fleetBusy) { cb.checked = true; return; }
  fleetBusy = true;
  cb.disabled = true;
  try {
    const d = await apiJson("/api/fleet", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ enabled: false })
    });
    renderFleetStatus(d.status, false);
    toast("Мониторинг парка выключен");
  } catch (e) {
    cb.checked = true;
    showFailure(e);
  } finally {
    fleetBusy = false;
    cb.disabled = false;
  }
}
async function saveFleet() {
  if (fleetBusy) return;
  fleetBusy = true;
  const btn = document.getElementById("btn-fleet-save");
  if (btn) btn.disabled = true;
  try {
    const d = await apiJson("/api/fleet", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(fleetFormBody())
    });
    renderFleetStatus(d.status);
    toast(d.status && d.status.enabled ? "Мониторинг парка включён" : "Мониторинг парка выключен");
  } catch (e) { showFailure(e); }
  finally {
    fleetBusy = false;
    if (btn) btn.disabled = false;
  }
}
function fleetTestText(r) {
  if (r && r.ok) {
    const win = r.update_window ? ` Окно обновлений: ${r.update_window}.` : "";
    return `Связь есть: сервер парка принял «пульс» за ${r.elapsed_ms} мс.${win}`;
  }
  return "Связи нет: " + ((r && r.error) || "неизвестная ошибка");
}
async function testFleet() {
  if (fleetBusy) return;
  fleetBusy = true;
  const btn = document.getElementById("btn-fleet-test");
  const out = document.getElementById("fleet-test-result");
  if (btn) { btn.disabled = true; btn.textContent = "Проверяем…"; }
  if (out) { out.classList.remove("hidden"); out.textContent = "Отправляем «пульс» на сервер парка…"; }
  try {
    const r = await (await apiFetch("/api/fleet/test", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(fleetFormBody()),
      signal: AbortSignal.timeout(30000)
    })).json();
    const text = fleetTestText(r);
    if (out) { out.textContent = text; out.style.color = r.ok ? "var(--ok)" : "var(--err)"; }
    toast(r.ok ? "Связь с сервером парка есть" : "Нет связи с сервером парка");
  } catch (e) {
    if (out) { out.textContent = "Связи нет: " + e.message; out.style.color = "var(--err)"; }
    showFailure(e);
  } finally {
    fleetBusy = false;
    if (btn) { btn.disabled = false; btn.textContent = "Проверить связь"; }
  }
}
let savedSbp;
async function toggleSbp(cb) {
  const saved = !!savedSbp?.enabled;
  if (cb.checked || !saved) { setFeatureUi("sbp", cb.checked, saved); return; }
  cb.disabled = true;
  try {
    // Пустой токен означает «оставить сохранённый».
    const settings = { ...savedSbp, enabled: false, secret_token: "" };
    await apiJson("/api/sbp", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(settings)
    });
    savedSbp = settings;
    setFeatureUi("sbp", false, false);
    document.getElementById("sbp-settings").querySelector("output").textContent = "";
    toast("Приём оплаты по СБП выключен");
  } catch (e) {
    cb.checked = true;
    showFailure(e);
  } finally { cb.disabled = false; }
}
async function loadSbp(){
  const form=document.getElementById('sbp-settings');
  if(!form)return;
  try {
    const response=await apiFetch('/api/sbp');
    if(!response.ok)throw Error();
    const settings=await response.json();
    for(const [key,value] of Object.entries(settings)){
      const field=form.elements.namedItem(key);
      if(!field)continue;
      if(field.type==='checkbox')field.checked=value;
      else field.value=value??'';
    }
    savedSbp=settings;
    setFeatureUi('sbp',!!settings.enabled,!!settings.enabled);
  } catch {form.querySelector('output').textContent='Не удалось загрузить настройки СБП'}
}
async function saveSbp(event){
  event.preventDefault();
  const form=event.target, data={};
  for(const field of form.elements){
    if(field.name)data[field.name]=field.type==='checkbox'?field.checked:field.type==='number'?field.valueAsNumber:field.value;
  }
  data.api_base_url ||= null;
  const output=form.querySelector('output');
  try {
    const response=await apiFetch('/api/sbp',{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify(data)});
    const result=await response.json();
    output.textContent=result.ok?'Настройки СБП сохранены':result.error;
    if(result.ok){
      form.elements.secret_token.value='';
      savedSbp={...data,secret_token:''};
      setFeatureUi('sbp',!!data.enabled,!!data.enabled);
    }
  } catch {output.textContent='Не удалось сохранить настройки СБП'}
}
// formsToo = false: не перечитывать формы, чтобы не стереть то, что ещё не сохранено.
async function loadSystemPanel(formsToo = true) {
  if (formsToo) {
    loadSbp();
    loadFleetPanel();
  }
  try {
    const [asD, scD, telD, updD] = await Promise.all([
      apiFetch("/api/autostart").then(r => r.json()),
      apiFetch("/api/shortcuts").then(r => r.json()).catch(() => null),
      apiFetch("/api/telemetry").then(r => r.json()),
      apiFetch("/api/update/status").then(r => r.json())
    ]);
    renderAutostart(asD);
    if (scD) {
      const scEl = document.getElementById("sys-shortcuts-desc");
      const scBtn = document.getElementById("btn-create-shortcut");
      if (scEl) {
        scEl.textContent = scD.desktop_exists ? "Создан. Открывает эту панель настроек" : "Пока не создан. Открывает эту панель настроек";
        scEl.title = scD.exe_path || "";
      }
      if (scBtn) {
        scBtn.textContent = scD.desktop_exists ? "Обновить ярлык" : "Создать ярлык";
      }
    }
    document.getElementById("sys-telemetry").checked = !!telD.enabled;
    document.getElementById("sys-telemetry-verbose").checked = !!telD.verbose_diagnostics;
    if (formsToo) document.getElementById("sys-telemetry-label").value = telD.diagnostic_label || "";
    document.getElementById("sys-telemetry-now").disabled = !telD.enabled;
    const telDesc = document.getElementById("sys-telemetry-desc");
    telDesc.textContent = !telD.enabled ? "Выключены: о сбоях на этой кассе поддержка не узнает"
      : telD.verbose_diagnostics ? "Включена расширенная диагностика: отправляются и подробные журналы"
      : "Помогают чинить сбои. Без ИНН, номеров карт, ФИО и чеков";
    telDesc.title = telD.endpoint || "";
    setFeatureUi("verbose", !!telD.verbose_diagnostics, !!telD.verbose_diagnostics);
    document.getElementById("sys-diag-note").classList.toggle("hidden", !!telD.enabled);
    renderUpdateStatus(updD);
  } catch (e) { showFailure(e); }
}
async function createShortcutsNow() {
  const btn = document.getElementById("btn-create-shortcut");
  const label = btn?.textContent;
  if (btn) { btn.disabled = true; btn.textContent = "Создаём…"; }
  try {
    const d = await (await apiFetch("/api/shortcuts", { method: "POST" })).json();
    toast(d.ok ? "Ярлык OpenKKM создан на Рабочем столе и в меню «Пуск»" : ("Ошибка: " + (d.error || "")));
    await loadSystemPanel(false);
  } catch (e) { showFailure(e); }
  finally {
    if (btn) {
      btn.disabled = false;
      if (btn.textContent === "Создаём…") btn.textContent = label;
    }
  }
}
function fmtVer(v) {
  const s = String(v || "").trim().replace(/^v+/i, "");
  return s ? ("v" + s) : "";
}
// Итог проверки обновлений: ошибка проверки — не «актуальная версия».
function updateCheckSummary(st) {
  if (st.update_available && st.latest_version) return "Доступна версия " + fmtVer(st.latest_version);
  if (st.last_error) return `Не удалось проверить обновления: ${st.last_error} (текущая версия ${fmtVer(st.current_version)})`;
  if (!st.checked_at) return `Текущая версия ${fmtVer(st.current_version)} · обновления ещё не проверялись`;
  return `Установлена актуальная версия ${fmtVer(st.current_version)}`;
}
// «сегодня в 09:12» или «26.12.2026 в 09:12».
function fmtCheckedAt(raw, now = new Date()) {
  const d = new Date(raw || NaN);
  if (isNaN(d.getTime())) return "";
  const p = n => String(n).padStart(2, "0");
  const day = d.toDateString() === now.toDateString()
    ? "сегодня" : `${p(d.getDate())}.${p(d.getMonth() + 1)}.${d.getFullYear()}`;
  return `${day} в ${p(d.getHours())}:${p(d.getMinutes())}`;
}
// Заголовок и пояснение карточки «Обновление».
function updateCardText(st) {
  const current = fmtVer(st.current_version);
  const checked = fmtCheckedAt(st.checked_at);
  const when = checked ? ` Проверено ${checked}.` : "";
  if (st.update_available && st.latest_version) {
    return ["Доступна новая версия " + fmtVer(st.latest_version), `Сейчас установлена ${current}.${when}`];
  }
  if (st.last_error) return ["Не удалось узнать о новой версии", updateCheckSummary(st)];
  if (!st.checked_at) return ["Обновления ещё не проверялись", `Сейчас установлена ${current}.`];
  return ["Установлена актуальная версия", `OpenKKM ${current}.${when}`];
}
// Почему обновление ждёт: [заголовок, пояснение] или null.
function updateNotice(st) {
  if (st.staged_restart_required) {
    return ["Обновление установлено, нужен перезапуск", "OpenKKM перезапустится сам. Если этого не произошло, закройте программу и откройте её снова."];
  }
  if (!st.update_available) return null;
  if (st.deferred_until_update_window) {
    return ["Обновление ждёт разрешённого времени", `Часы обновления задаёт сервер вашей сети${st.update_window ? ": " + st.update_window : ""}. Можно не ждать и установить сейчас.`];
  }
  if (st.deferred_until_shift_closed) {
    const after = st.auto_apply ? "После закрытия смены оно установится само." : "После закрытия смены нажмите «Установить сейчас».";
    return ["Смена открыта, обновление ждёт её закрытия", after + " Если установить сейчас, смена останется открытой, но на время перезапуска касса будет недоступна."];
  }
  return null;
}
let lastUpdateStatus;
let updateInstalling = false;
function renderUpdateStatus(st) {
  lastUpdateStatus = st;
  const el = id => document.getElementById(id);
  const text = (id, value) => { const node = el(id); if (node) node.textContent = value; };
  const btn = el("btn-apply-update");
  const autoCb = el("sys-upd-auto");
  const shiftCb = el("sys-upd-shift");
  if (autoCb) autoCb.checked = !!st.auto_apply;
  if (shiftCb) shiftCb.checked = st.auto_apply_only_when_shift_closed !== false;
  renderUpdateBanner();
  // Во время установки карточкой управляет applyUpdate.
  if (updateInstalling) return;
  const available = !!(st.update_available && st.latest_version);
  const [title, details] = updateCardText(st);
  text("sys-update-title", title);
  text("sys-update-text", details);
  text("top-update-text", available ? "Обновить до " + fmtVer(st.latest_version) : "Проверить обновления");
  text("top-update-short", available ? "Обновить" : "Обновления");
  btn.classList.toggle("hidden", !available);
  el("update-card")?.classList.toggle("accent", available);
  const check = el("btn-check-update");
  if (check) {
    check.textContent = available ? "Проверить ещё раз" : "Проверить обновления";
    check.className = available ? "btn" : "btn primary";
  }
  const notice = st.install_blocked_reason ? null : updateNotice(st);
  el("sys-update-notice")?.classList.toggle("hidden", !notice);
  text("sys-update-notice-title", notice ? notice[0] : "");
  text("sys-update-notice-text", notice ? notice[1] : "");
  // Установка из интерфейса невозможна (например, каталог программы недоступен для записи):
  // показываем причину рядом с кнопкой и не предлагаем заведомо неудачную установку.
  const blocked = document.getElementById("sys-update-blocked");
  const reason = st.install_blocked_reason || "";
  if (blocked) {
    blocked.textContent = reason ? "Автоматическая установка недоступна: " + reason : "";
    blocked.classList.toggle("hidden", !reason);
  }
  btn.disabled = !!reason;
  btn.title = reason;
}
function updateSnoozed(version) {
  try { return sessionStorage.getItem("openkkm_update_later") === version; } catch { return false; }
}
// Полоса над разделами; на вкладке «Система» её заменяет карточка обновления.
function renderUpdateBanner() {
  const banner = document.getElementById("update-banner");
  const st = lastUpdateStatus;
  if (!banner || !st) return;
  const show = !!(st.update_available && st.latest_version) && !updateInstalling &&
    activeTab !== "system" && !updateSnoozed(st.latest_version);
  banner.classList.toggle("hidden", !show);
  if (!show) return;
  const blocked = !!st.install_blocked_reason;
  document.getElementById("update-banner-title").textContent = "Доступна новая версия " + fmtVer(st.latest_version);
  document.getElementById("update-banner-text").textContent = `Сейчас установлена ${fmtVer(st.current_version)}. ` + (blocked
    ? "Сама она не установится: откройте подробности."
    : st.deferred_until_shift_closed ? "Обновление ждёт закрытия смены."
    : "После установки OpenKKM перезапустится сам.");
  document.getElementById("update-banner-apply").textContent = blocked ? "Подробнее" : "Установить";
}
async function saveUpdaterPolicy() {
  try {
    const auto_apply = document.getElementById("sys-upd-auto").checked;
    const auto_apply_only_when_shift_closed = document.getElementById("sys-upd-shift").checked;
    const d = await apiJson("/api/update/config", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ auto_apply, auto_apply_only_when_shift_closed })
    });
    if (d.status) renderUpdateStatus(d.status);
    toast(auto_apply ? "Обновления будут устанавливаться автоматически" : "Автоматическая установка обновлений выключена");
  } catch (e) {
    if (lastUpdateStatus) renderUpdateStatus(lastUpdateStatus);
    showFailure(e);
  }
}
async function toggleSystemOption(key, enabled, label) {
  const cb = document.getElementById("sys-" + key);
  cb.disabled = true;
  try {
    const url = "/api/" + key;
    await apiJson(url, { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ enabled }) });
    const status = await apiJson(url, {cache:"no-store"});
    cb.checked = !!status.enabled;
    toast(cb.checked === enabled ? label + (enabled ? ": включено" : ": выключено")
      : status.problem === "disabled_by_windows" ? "Автозапуск отключён в Windows"
      : "Сервер не применил выбранное значение");
  } catch (e) {
    cb.checked = !enabled;
    showFailure(e);
    return;
  } finally { cb.disabled = false; }
  await loadSystemPanel(false);
}
function renderAutostart(st) {
  const el = id => document.getElementById(id);
  const offInWindows = st.problem === "disabled_by_windows";
  el("sys-autostart").checked = !!st.enabled;
  // Запрет, заданный в Windows, программа не снимает: переключатель ничего бы не изменил.
  el("sys-autostart").disabled = offInWindows;
  const desc = el("sys-autostart-desc");
  desc.textContent = st.error
    ? "Не удалось узнать состояние: " + st.error
    : st.enabled ? "OpenKKM включается сразу после входа в систему"
    : "После перезагрузки OpenKKM придётся запускать вручную";
  desc.title = st.method || "";
  el("sys-autostart-path").textContent = st.target || "";
  el("sys-autostart-broken").classList.toggle("hidden", st.problem !== "broken");
  el("sys-autostart-windows").classList.toggle("hidden", !offInWindows);
}
async function fixAutostart() {
  const btn = document.getElementById("btn-autostart-fix");
  btn.disabled = true;
  try { await toggleAutostart(true); } finally { btn.disabled = false; }
}
async function recheckAutostart() {
  const btn = document.getElementById("btn-autostart-recheck");
  btn.disabled = true;
  try {
    const st = await apiJson("/api/autostart", {cache: "no-store"});
    renderAutostart(st);
    toast(st.enabled ? "Автозапуск: включено"
      : st.problem === "disabled_by_windows" ? "Автозапуск всё ещё отключён в Windows"
      : "Автозапуск: выключено");
  } catch (e) { showFailure(e); }
  finally { btn.disabled = false; }
}
function toggleAutostart(enabled) { return toggleSystemOption("autostart", enabled, "Автозапуск"); }
function toggleTelemetry(enabled) { return toggleSystemOption("telemetry", enabled, "Отчёты об ошибках"); }
async function saveDiagnostics() {
  const [enabled, verbose, label, save] = ["sys-telemetry","sys-telemetry-verbose","sys-telemetry-label","sys-telemetry-save"].map(id => document.getElementById(id));
  const controls = [enabled, verbose, label, save];
  controls.forEach(el => el.disabled = true);
  try {
    await apiJson("/api/telemetry", {method:"POST", headers:{"Content-Type":"application/json"},
      body:JSON.stringify({enabled:enabled.checked, verbose_diagnostics:verbose.checked, diagnostic_label:label.value.trim()})});
    toast("Настройки диагностики сохранены");
  } catch (e) { showFailure(e); }
  finally {
    await loadSystemPanel(false);
    controls.forEach(el => el.disabled = false);
  }
}
async function sendDiagnostics(btn) {
  if (!confirm("Отправить в поддержку OpenKKM метку кассы или имя компьютера, состояние устройств и журналы с реквизитами чеков?")) return;
  btn.disabled = true;
  try {
    await apiJson("/api/telemetry/diag-now", {method:"POST"});
    toast("Диагностический снимок отправлен");
  } catch (e) { showFailure(e); }
  finally { btn.disabled = false; }
}
async function checkUpdates() {
  const btn = document.getElementById("btn-check-update");
  if (updateInstalling || btn.disabled) return;
  btn.disabled = true;
  btn.textContent = "Проверяем…";
  try {
    lastUpdateStatus = await (await apiFetch("/api/update/check", { method: "POST" })).json();
    toast(updateCheckSummary(lastUpdateStatus));
  } catch (e) { showFailure(e); }
  finally {
    btn.disabled = false;
    btn.textContent = "Проверить обновления";
    if (lastUpdateStatus) renderUpdateStatus(lastUpdateStatus);
  }
}
// Тихое обновление состояния: сбой не отвлекает кассира сообщением.
async function loadUpdateStatus() {
  try { renderUpdateStatus(await apiJson("/api/update/status", {cache: "no-store"})); } catch {}
}
let updatePollStarted = false;
function startUpdateStatusPoll() {
  loadUpdateStatus();
  if (updatePollStarted) return;
  updatePollStarted = true;
  // Первая фоновая проверка сервера идёт через 15 секунд после запуска.
  setTimeout(loadUpdateStatus, 25000);
  setInterval(() => { if (!document.hidden) loadUpdateStatus(); }, 600000);
}
// Кнопка вверху страницы: показать найденное обновление или проверить, есть ли оно.
function topUpdateClick() {
  openUpdateCard(false);
  if (!lastUpdateStatus?.update_available) return checkUpdates();
}
function openUpdateCard(install) {
  switchTab("system");
  document.getElementById("update-card").scrollIntoView({block: "center"});
  if (install && !lastUpdateStatus?.install_blocked_reason) return installUpdate();
}
function snoozeUpdate() {
  try { sessionStorage.setItem("openkkm_update_later", lastUpdateStatus?.latest_version || ""); } catch {}
  document.getElementById("update-banner").classList.add("hidden");
}
// Открытую смену прерываем перезапуском только после явного согласия.
function installUpdate() {
  if (!lastUpdateStatus?.deferred_until_shift_closed) return applyUpdate();
  if (!window.confirm("Смена открыта. Установить обновление сейчас?\n\nСмена останется открытой, но на время перезапуска касса будет недоступна.")) return;
  return applyUpdate(true);
}
async function applyUpdate(force = false) {
  if (updateInstalling) return;
  updateInstalling = true;
  renderUpdateBanner();
  const btn = document.getElementById("btn-apply-update");
  const checkBtn = document.getElementById("btn-check-update");
  const txt = document.getElementById("sys-update-text");
  const progBox = document.getElementById("sys-update-progress");

  btn.disabled = true;
  if (checkBtn) checkBtn.disabled = true;
  btn.textContent = "Устанавливаем…";
  progBox.classList.remove("hidden");
  const t0 = performance.now();
  progBox.innerHTML = `
    <div class="scan-box">
      <div class="scan-head" style="margin-bottom:8px;">
        <div class="scan-title"><span class="spinner"></span><span id="upd-stage">Скачиваем и проверяем обновление…</span></div>
        <span class="meta" id="upd-sec">0 сек</span>
      </div>
      <div class="prog-track" style="margin-bottom:0;"><div class="prog-fill" id="upd-bar" style="width:14%"></div></div>
    </div>`;

  const updTimer = setInterval(() => {
    const sec = Math.floor((performance.now() - t0) / 1000);
    const secEl = document.getElementById("upd-sec");
    const barEl = document.getElementById("upd-bar");
    if (secEl) secEl.textContent = sec + " сек";
    if (barEl) barEl.style.width = Math.min(86, 14 + sec * 8) + "%";
  }, 400);

  try {
    const reqOpts = { method: "POST", signal: AbortSignal.timeout(60000) };
    if (force) {
      reqOpts.headers = { "Content-Type": "application/json" };
      reqOpts.body = JSON.stringify({ force: true });
    }
    const d = await apiJson("/api/update/apply", reqOpts);
    clearInterval(updTimer);
    const barEl = document.getElementById("upd-bar");
    const stageEl = document.getElementById("upd-stage");
    if (barEl) barEl.style.width = "100%";
    toast(d.message || "Обновление установлено");
    if (d.restarting) {
      const prevVer = document.getElementById("ver-pill").textContent.trim();
      let seenDown = false;
      if (stageEl) stageEl.textContent = "Обновление установлено. Перезапускаем OpenKKM, страница обновится сама…";
      txt.textContent = "Перезапуск на новую версию…";
      btn.textContent = "Перезапуск…";
      const deadline = performance.now() + 60000;
      while (performance.now() < deadline) {
        await new Promise(resolve => setTimeout(resolve, Math.min(900, deadline - performance.now())));
        const remaining = deadline - performance.now();
        if (remaining <= 0) break;
        const controller = new AbortController();
        const timer = setTimeout(() => controller.abort(), Math.min(4000, remaining));
        try {
          const st = await apiJson("/api/wizard/status", {cache:"no-store", signal:controller.signal});
          if (st.version && (seenDown || fmtVer(st.version) !== prevVer)) {
            location.reload();
            return;
          }
        } catch { seenDown = true; }
        finally { clearTimeout(timer); }
      }
      throw new Error("OpenKKM не ответил за 60 секунд после перезапуска. Обновите страницу, а если она не откроется, запустите OpenKKM с ярлыка.");
    } else {
      progBox.textContent = d.message || "Обновление установлено.";
    }
  } catch (e) {
    const message = e.message;
    if (e.status === 409 && !force) {
      progBox.innerHTML = `<div class="alert-bar flat"><b>Обновление отложено</b>${esc(sentence(message))} Открытая смена при перезапуске сохраняется.
        <div class="actions"><button class="btn" onclick="applyUpdate(true)">Всё равно установить</button></div>
      </div>`;
      toast("Обновление отложено");
    } else {
      progBox.innerHTML = `<div class="alert-bar error flat"><b>Обновление не завершено</b>${esc(message)}</div>`;
      toast("Обновление не завершено");
    }
  } finally {
    clearInterval(updTimer);
    updateInstalling = false;
    btn.disabled = !!lastUpdateStatus?.install_blocked_reason;
    if (checkBtn) checkBtn.disabled = false;
    btn.textContent = "Установить сейчас";
    if (lastUpdateStatus) renderUpdateStatus(lastUpdateStatus);
  }
}
function preset(name) {
  const map = {
    List: { Command: "List" },
    XReport: { Command: "XReport", NumDevice: 1, IdCommand: "x-" + Date.now() },
    OfdReport: { Command: "OfdReport", NumDevice: 1, IdCommand: "ofd-" + Date.now() },
    GetDataKKT: { Command: "GetDataKKT", NumDevice: 1 },
    PayCard: { Command: "PayByPaymentCard", NumDevice: 2, Amount: 250.00, IdCommand: "pay-" + Date.now() },
    Marking: { Command: "GetGoodCodeData", BarCode: "010463010678999621VI3)2oZSN_nXf\u001d91EE06\u001d92qb+DR9KnvMyxLaK+lTQweY+e2rWD85W+QrauD1pVzTk=" }
  };
  document.getElementById("cmd-json").value = JSON.stringify(map[name] || { Command: "List" }, null, 2);
}
async function execJson() {
  try {
    const out = document.getElementById("cmd-out");
    const pretty = document.getElementById("cmd-pretty");
    const meta = document.getElementById("exec-meta");
    out.classList.add("hidden");
    if (pretty) {
      pretty.classList.remove("hidden");
      pretty.innerHTML = `<div class="cmd-card"><div class="cmd-card-title"><span class="spinner"></span>Выполнение команды…</div></div>`;
    }
    const t0 = performance.now();
    const rawBody = document.getElementById("cmd-json").value;
    const body = JSON.parse(rawBody);
    const cmdName = body.Command;
    const parsed = await executeWithPoll(body, (sec,d) => {
      meta.textContent = "Выполняется · " + sec + " с · IdCommand " + d.IdCommand;
      if (pretty) pretty.innerHTML = commandNotice(d);
    });
    const ms = Math.round(performance.now() - t0);
    meta.textContent = commandState(parsed).label + " · " + ms + " мс";
    if (pretty) {
      pretty.innerHTML = renderParsedCommandResult(cmdName || parsed.Command, parsed, ms, `document.getElementById('cmd-pretty').classList.add('hidden')`);
    } else {
      out.classList.remove("hidden");
      out.textContent = JSON.stringify(parsed, null, 2);
    }
  } catch (e) {
    const pretty = document.getElementById("cmd-pretty");
    if (pretty) {
      pretty.classList.remove("hidden");
      pretty.innerHTML = `<div class="alert-bar error" style="margin:0;">${esc(e.message)}</div>`;
    }
    showFailure(e);
  }
}

let activeLogFilter = "all";
let activeLogFile = "";

function setLogFilter(flt, btn) {
  activeLogFilter = flt;
  document.querySelectorAll("#log-filter-pills button").forEach(b => b.classList.remove("primary"));
  if (btn) btn.classList.add("primary");
  loadLogsPanel();
}

function fmtSize(bytes) {
  if (bytes < 1024) return bytes + " Б";
  if (bytes < 1048576) return (bytes / 1024).toFixed(1).replace(".", ",") + " КБ";
  return (bytes / 1048576).toFixed(2).replace(".", ",") + " МБ";
}

let logLines = [], logCount = 100, logRequest = 0;
function logEvent(line) {
  const match = line.match(/^\S+ (\d\d:\d\d:\d\d)(?:\.\d+)? \[(\w+)\s*\]\s+(\w+)\s*(.*)$/);
  if (!match) return '<div class="log-row">' + esc(line) + '</div>';
  const [,time,cat,level,details] = match;
  const [name,color] = ({__proto__:null,CHECK:["Чек","info"],CARD:["Оплата","ok"],SHIFT:["Смена","warn"],ERROR:["Ошибка","err"]})[cat] || ["Система",""];
  const missing = cat==="SYSTEM" && level==="NOT_FOUND";
  const error = cat==="ERROR" || (!missing && /^(ERR|ERROR|NOT_FOUND|NOT_RUN|EGAIS_ERR)$/.test(level));
  const success = /^(OK|CACHED)$/.test(level);
  const unknown = level==="INDETERMINATE";
  const head = details.match(/^dev=(.*?) cmd=(\S+)\s*(.*)$/);
  const ms = head && head[3].match(/\bms=(\d+)\b/);
  const labels = {type:"Тип",card:"Картой",cash:"Наличными",amount:"Сумма","check#":"Чек №","shift#":"Смена №",tid:"Терминал",rrn:"RRN",err:"Ошибка",warn:"Внимание",items:"Позиций",id:"ID"};
  const commands = {__proto__:null,RegisterCheck:"Регистрация чека",PayByPaymentCard:"Оплата картой",ReturnPaymentByPaymentCard:"Возврат на карту",OpenShift:"Открытие смены",CloseShift:"Закрытие смены",DeviceTest:"Проверка связи",Settlement:"Сверка итогов",CloseShiftWithSettlement:"Закрытие смены и сверка итогов",XReport:"X-отчёт",OfdReport:"Очередь ОФД",GetDataKKT:"Состояние кассы",OpenCashDrawer:"Денежный ящик",GetWeight:"Взвешивание",ReadBarcode:"Считывание штрихкода",GetRezult:"Запрос результата"};
  const desc = head ? head[3].replace(/\bms=\d+\b/,"").trim().split(/\s+(?=[\w#]+=)/).filter(Boolean).map(part=>{
    const i=part.indexOf("="), key=part.slice(0,i);
    return Object.hasOwn(labels,key) ? labels[key]+" "+part.slice(i+1).replace(/^"|"$/g,"") : part;
  }).join(" · ") : details;
  const title = head ? (commands[head[2]] || head[2])+" · "+head[1] : "";
  return '<div class="log-row"><time>'+esc(time)+'</time><span class="badge '+esc(color)+'">'+esc(name)+'</span>'+
    '<span class="badge '+(error?"err":success?"ok":unknown?"warn":"info")+'">'+(missing?"Не найдена":error?"Ошибка":success?"Успешно":unknown?"Сверка":"Событие")+'</span>'+
    '<div class="log-body"><b>'+esc(title)+'</b>'+esc(desc)+'</div><small>'+esc(ms ? ms[1]+" мс":"")+'</small></div>';
}
function renderLogs(reset=false) {
  if (reset) logCount=100;
  const query=document.getElementById("log-search").value.trim().toLowerCase();
  const raw=document.getElementById("log-raw").checked;
  const box=document.getElementById("log-lines-box");
  const matches=logLines.filter(line=>line.toLowerCase().includes(query));
  const rows=matches.slice(0,logCount);
  box.classList.toggle("raw",raw && rows.length>0);
  box.innerHTML=rows.length ? (raw ? esc(rows.join("\n")) : rows.map(logEvent).join("")) : logsEmptyHtml(query);
  document.getElementById("log-more").hidden=matches.length<=logCount;
}
function logsEmptyHtml(query) {
  return query || activeLogFilter !== "all"
    ? '<div class="callout"><b>Записей не найдено</b><div>Измените запрос, выберите другой день или сбросьте фильтры.</div><div class="actions"><button class="btn" onclick="resetLogFilters()">Показать все записи</button></div></div>'
    : '<div class="callout"><b>Записей пока нет</b><div>Они появятся после первой операции на кассе или терминале.</div></div>';
}
function resetLogFilters() {
  document.getElementById("log-search").value = "";
  setLogFilter("all", document.querySelector('#log-filter-pills [data-flt="all"]'));
}
async function loadLogsPanel() {
  const sel = document.getElementById("log-file-select");
  const box = document.getElementById("log-lines-box");
  const meta = document.getElementById("log-dir-meta");
  const request = ++logRequest;
  const chosen = sel && sel.value ? sel.value : activeLogFile;
  const qs = new URLSearchParams({ filter: activeLogFilter, limit: "2000" });
  if (chosen) qs.set("file", chosen);
  try {
    const d = await (await apiFetch("/api/logs?" + qs.toString())).json();
    if (request !== logRequest) return;
    const files = d.files || [];
    activeLogFile = d.active_file || "";
    sel.innerHTML = files.length
      ? files.map(f => `<option value="${esc(f.name)}" ${f.name === activeLogFile ? "selected" : ""}>${esc(f.name)} (${fmtSize(f.size_bytes)} · ${esc(f.modified)})</option>`).join("")
      : `<option value="">Файлов логов пока нет</option>`;
    document.getElementById("btn-log-download").disabled = !activeLogFile;
    meta.innerHTML = d.log_dir
      ? `Папка логов: <code>${esc(d.log_dir)}</code> · Загружено строк: ${(d.lines || []).length} (новые сверху)`
      : "Журнал не сохраняется на диск: в настройках не задана папка данных";
    logLines = d.lines || [];
    renderLogs(true);
  } catch (e) {
    if (request !== logRequest) return;
    logLines=[];
    renderLogs(true);
    box.innerHTML = `<div class="callout warn"><b>Не удалось загрузить журнал</b><div>${esc(sentence(e.message))} Нажмите «Обновить».</div></div>`;
  }
}

function downloadActiveLog() {
  if (!activeLogFile) { toast("Нет файла для скачивания"); return; }
  location.href = "/api/logs/download/" + encodeURIComponent(activeLogFile);
}

async function openLogsFolder() {
  try {
    const d = await (await apiFetch("/api/logs/open-folder", { method: "POST" })).json();
    if (!d.ok) toast("Ошибка: " + (d.error || ""));
  } catch (e) { showFailure(e); }
}

function diagFileName(disposition) {
  const m = /filename="([^"]+)"/.exec(disposition || "");
  return m ? m[1] : "openkkm-diag.zip";
}
// Диагностический архив: GET с CSRF-токеном (apiFetch), сохранение через ссылку на Blob.
async function downloadDiagArchive(btn) {
  const caption = btn ? btn.textContent : "";
  if (btn) { btn.disabled = true; btn.textContent = "Собираем архив…"; }
  try {
    const opts = { cache: "no-store" };
    if (typeof AbortSignal !== "undefined" && AbortSignal.timeout) opts.signal = AbortSignal.timeout(180000);
    const r = await apiFetch("/api/diag/archive", opts);
    const blob = await r.blob();
    const name = diagFileName(r.headers.get("Content-Disposition"));
    const url = URL.createObjectURL(blob);
    const a = document.createElement("a");
    a.href = url;
    a.download = name;
    document.body.appendChild(a);
    a.click();
    a.remove();
    setTimeout(() => URL.revokeObjectURL(url), 60000);
    toast("Архив " + name + " (" + fmtSize(blob.size) + ") сохранён в «Загрузки». Пароли и персональные данные в нём скрыты — отправьте файл в поддержку");
  } catch (e) {
    showFailure(e);
  } finally {
    if (btn) { btn.disabled = false; btn.textContent = caption; }
  }
}

async function bootstrap() {
  initTheme();
  try {
    const st = await apiJson("/api/wizard/status", {cache:"no-store"});
    setWizardOptions(st);
    if (st.version) {
      document.getElementById("ver-pill").textContent = fmtVer(st.version);
      document.getElementById("footer-ver").textContent = fmtVer(st.version);
    }
    const forceSetup = location.pathname === "/setup";
    if (forceSetup || !st.onboarding_completed) {
      openWizard(1, st);
      return;
    }
  } catch (e) { showFailure(e); }
  showSettings();
  openHashTab();
}
// Прямые ссылки на вкладки: /#system, /#logs и другие.
function openHashTab() {
  const id = location.hash.slice(1);
  if (id === activeTab || document.getElementById("settings-view").classList.contains("hidden")) return;
  const btn = [...document.querySelectorAll("[data-tab]")].find(b => b.dataset.tab === id);
  if (btn) switchTab(id, btn);
}
window.addEventListener("hashchange", openHashTab);
bootstrap();
</script>
</body>
</html>
"##;

#[cfg(test)]
mod tests {
    use super::INDEX_HTML;

    #[test]
    fn menu_shows_focus_and_fields_have_labels() {
        for part in [
            ":is(.btn, .step-pill, .nav-item, .nav-toggle, summary, a):focus-visible",
            r#"id="cmd-json" class="code" aria-label="Команда в формате JSON""#,
        ] {
            assert!(INDEX_HTML.contains(part), "{part}");
        }
    }
}
