#!/usr/bin/env node
// Render docs/*.md to docs-site/docs/*.html with the site's own layout.
// Subset renderer: headings, fenced code, tables, lists, blockquotes, hr,
// paragraphs, links, images, inline code, bold, em. Anything else passes as text.
"use strict";

const fs = require("fs");
const path = require("path");

const ROOT = path.resolve(__dirname, "..");
const DOCS = path.join(ROOT, "docs");
const OUT = path.join(__dirname, "docs");

function esc(s) {
  return s.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;");
}

function inline(s) {
  let out = esc(s);
  out = out.replace(/`([^`]+)`/g, (_, c) => `<code>${c}</code>`);
  out = out.replace(/\*\*([^*]+)\*\*/g, "<strong>$1</strong>");
  out = out.replace(/\*([^*]+)\*/g, "<em>$1</em>");
  out = out.replace(/!\[([^\]]*)\]\(([^)\s]+)[^)]*\)/g, (_, alt, src) => `<img src="${src}" alt="${alt}">`);
  out = out.replace(/\[([^\]]+)\]\(([^)\s]+)[^)]*\)/g, (_, text, href) => {
    const cls = /^https?:|^#/.test(href) ? "" : ' class="link"';
    let h = href.endsWith(".md") ? href.replace(/\.md$/, ".html") : href;
    // repo-root files that are not part of the rendered site: link to GitHub
    if (/^\.\.\/(AGENTS|README|SECURITY)\.html$/.test(h)) {
      const f = h.replace(/^\.\.\//, "").replace(/\.html$/, ".md");
      h = `https://github.com/mahyartdb/tele-cli/blob/main/${f}`;
    }
    return `<a${cls} href="${h}">${text}</a>`;
  });
  return out;
}

function slug(s) {
  return s.toLowerCase().replace(/[^a-z0-9\s-]/g, "").trim().replace(/\s+/g, "-");
}

function render(md) {
  const lines = md.split(/\r?\n/);
  const out = [];
  let i = 0;
  const flushP = (buf) => { if (buf.length) out.push(`<p>${inline(buf.join(" "))}</p>`); buf.length = 0; };

  while (i < lines.length) {
    const line = lines[i];

    if (/^```/.test(line)) {
      const lang = line.slice(3).trim();
      const buf = [];
      i++;
      while (i < lines.length && !/^```/.test(lines[i])) { buf.push(lines[i]); i++; }
      i++;
      out.push(`<pre class="code-block"${lang ? ` data-lang="${esc(lang)}"` : ""}><code>${esc(buf.join("\n"))}</code></pre>`);
      continue;
    }

    const h = line.match(/^(#{1,4})\s+(.*)$/);
    if (h) {
      const text = h[2].replace(/#+\s*$/, "");
      const level = h[1].length;
      out.push(`<h${level} id="${slug(text)}">${inline(text)}</h${level}>`);
      i++;
      continue;
    }

    if (/^\s*(---+|\*\*\*+)\s*$/.test(line)) { out.push("<hr>"); i++; continue; }

    if (/^\s*\|.*\|\s*$/.test(line) && i + 1 < lines.length && /^\s*\|[\s:|-]+\|\s*$/.test(lines[i + 1])) {
      const cells = (r) => r.trim().replace(/^\|/, "").replace(/\|$/, "").split("|").map((c) => c.trim());
      const head = cells(line);
      i += 2;
      const rows = [];
      while (i < lines.length && /^\s*\|.*\|\s*$/.test(lines[i])) { rows.push(cells(lines[i])); i++; }
      out.push('<div class="tbl-wrap"><table class="tbl"><thead><tr>' +
        head.map((c) => `<th>${inline(c)}</th>`).join("") +
        "</tr></thead><tbody>" +
        rows.map((r) => "<tr>" + head.map((_, k) => `<td>${inline(r[k] || "")}</td>`).join("") + "</tr>").join("") +
        "</tbody></table></div>");
      continue;
    }

    const ul = line.match(/^\s*[-*]\s+/);
    const ol = line.match(/^\s*\d+[.)]\s+/);
    if (ul || ol) {
      const tag = ul ? "ul" : "ol";
      const item = /^\s*(?:[-*]|\d+[.)])\s+/;
      const buf = [];
      while (i < lines.length && (item.test(lines[i]) || /^\s{2,}\S/.test(lines[i]) || (buf.length && /^\s*$/.test(lines[i]) && i + 1 < lines.length && item.test(lines[i + 1])))) {
        if (item.test(lines[i])) buf.push(lines[i].replace(item, ""));
        else if (!/^\s*$/.test(lines[i])) buf[buf.length - 1] += " " + lines[i].trim();
        i++;
      }
      out.push(`<${tag}>` + buf.map((t) => `<li>${inline(t)}</li>`).join("") + `</${tag}>`);
      continue;
    }

    if (/^>\s?/.test(line)) {
      const buf = [];
      while (i < lines.length && /^>\s?/.test(lines[i])) { buf.push(lines[i].replace(/^>\s?/, "")); i++; }
      out.push(`<blockquote><p>${inline(buf.join(" "))}</p></blockquote>`);
      continue;
    }

    if (/^\s*$/.test(line)) { i++; continue; }

    const buf = [line.trim()];
    i++;
    while (i < lines.length && !/^\s*$/.test(lines[i]) && !/^(#{1,4}\s|```|\s*[-*]\s|\s*\d+[.)]\s|>|\s*\|)/.test(lines[i])) { buf.push(lines[i].trim()); i++; }
    flushP(buf);
  }
  return out.join("\n");
}

const PAGES = [
  ["getting-started", "Getting started"],
  ["examples", "Examples"],
  ["cli-contract", "CLI contract"],
  ["architecture", "Architecture"],
  ["security", "Security"],
  ["capabilities", "Capabilities"],
  ["contributing", "Contributing"],
  ["observability", "Observability"],
  ["release", "Release"],
  ["ci", "CI"],
  ["live-testing", "Live testing"],
  ["perf-baselines", "Performance baselines"],
  ["README", "All docs"],
];

const EXTRA = [
  ["../CONTRIBUTING", "Contributing"],
  ["agents/domain", "Domain docs"],
  ["agents/issue-tracker", "Issue tracker"],
  ["agents/triage-labels", "Triage labels"],
  ["decisions/001-session-kernel", "ADR-001: Session kernel"],
  ["decisions/002-capability-matrix", "ADR-002: Capability matrix"],
  ["decisions/003-cli-json-contract", "ADR-003: CLI JSON contract"],
  ["decisions/004-flood-and-parallel", "ADR-004: Flood and parallel"],
  ["decisions/005-unpublished-until-want-done", "ADR-005: Unpublished until want done"],
  ["decisions/006-rust-grammers", "ADR-006: Rust and grammers pivot"],
  ["decisions/007-product-scope-v1", "ADR-007: Product scope v1"],
  ["decisions/008-per-account-flood-weights", "ADR-008: Per-account flood weights"],
  ["decisions/009-hardening-perf-scope", "ADR-009: Hardening and performance scope"],
];

const NAV = `<header class="nav nav--centre"><div class="wrap nav__bar"><a class="skip-link" href="#top">Skip to content</a><a class="nav__logo" href="../"><span class="mark" data-mark="stack" aria-hidden="true"></span>tele</a><nav class="nav__links" aria-label="Main"><div class="nav__item"><a class="nav__link" href="../#product">Product</a></div><div class="nav__item"><a class="nav__link" href="../#features">Features</a></div><div class="nav__item"><a class="nav__link" href="../#agents">Agents</a></div><div class="nav__item"><a class="nav__link" href="index.html" aria-current="page">Docs</a></div></nav><div class="nav__actions"><button class="theme-toggle" type="button" data-theme-toggle aria-label="Switch color theme"><svg class="ico-moon" viewBox="0 0 24 24" aria-hidden="true"><path d="M20 14.5A8.5 8.5 0 0 1 9.5 4 8.5 8.5 0 1 0 20 14.5Z"/></svg><svg class="ico-sun" viewBox="0 0 24 24" aria-hidden="true"><circle cx="12" cy="12" r="4"/><path d="M12 2.5v2.5M12 19v2.5M2.5 12H5M19 12h2.5M4.9 4.9l1.8 1.8M17.3 17.3l1.8 1.8M19.1 4.9l-1.8 1.8M6.7 17.3l-1.8 1.8"/></svg></button><a class="btn btn--primary" href="../#install">Install tele</a></div><button class="nav__toggle" type="button" aria-expanded="false" aria-label="Menu"><svg width="18" height="18" viewBox="0 0 18 18" aria-hidden="true"><path d="M2 5h14M2 13h14" stroke="currentColor" stroke-width="1.6" stroke-linecap="round"/></svg></button></div></header>`;

const FOOT = `<footer class="footer closing footer--statement ground-inverse doc-foot" id="contact"><div class="wrap"><div class="closing__cta close--type"><div class="section-head"><h2>Tele drives real Telegram accounts from your terminal</h2><p>MIT licensed. No bot tokens.</p></div><a class="btn btn--primary btn--xl btn--wide" href="../#install">Install tele<svg class="m-arrow" viewBox="0 0 12 12" aria-hidden="true"><path class="m-arrow__stem" d="M1 6h8"/><path class="m-arrow__head" d="M4.5 2.5 8 6l-3.5 3.5"/></svg></a></div><div class="closing__links"><div class="grid"><div class="span-4 stack-4"><a class="nav__logo" href="../"><span class="mark" data-mark="stack" aria-hidden="true"></span>tele</a><p class="footer__lede">Telegram from the terminal.</p></div><div class="span-2 footer__col"><h3>Docs</h3><ul><li><a href="getting-started.html">Getting started</a></li><li><a href="examples.html">Examples</a></li><li><a href="cli-contract.html">CLI contract</a></li><li><a href="index.html">All docs</a></li></ul></div><div class="span-2 footer__col"><h3>Project</h3><ul><li><a href="https://github.com/mahyartdb/tele-cli">GitHub</a></li><li><a href="https://github.com/mahyartdb/tele-cli/releases">Releases</a></li><li><a href="security.html">Security</a></li><li><a href="../CONTRIBUTING.html">Contributing</a></li></ul></div></div><div class="footer__legal"><span>&copy; 2026 tele &nbsp; <a href="https://github.com/mahyartdb/tele-cli/blob/main/LICENSE">MIT License</a></span></div></div></div></footer>`;

function page(rel, title, bodyHtml, docLinks) {
  const up = "../".repeat(rel.split("/").length);
  const links = docLinks.map(([r, t]) => `<li><a href="${r}.html">${t}</a></li>`).join("");
  return `<!doctype html>
<html lang="en" data-type="software" data-radius="soft" data-buttons="arrow" data-motion>
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1, viewport-fit=cover">
<title>${title} · tele</title>
<meta name="description" content="${title} — tele, the Telegram CLI for people who script.">
<link rel="icon" href="${up}assets/favicon.svg" type="image/svg+xml">
<meta name="theme-color" content="#0e0e0d">
<link rel="preconnect" href="https://fonts.googleapis.com"><link rel="preconnect" href="https://fonts.gstatic.com" crossorigin>
<link href="https://fonts.googleapis.com/css2?family=Chivo:wght@400..700&family=Chivo+Mono:wght@400..500&display=swap" rel="stylesheet">
<link rel="stylesheet" href="${up}assets/system.css">
<link rel="stylesheet" href="${up}assets/motion/motion.css">
<link rel="stylesheet" href="${up}assets/icons/icon.css">
<style>
:root {
  --p-bg: #0e0e0d; --p-surface: #1b1b19; --p-ink: #f2f2ef; --p-muted: #9d9d97;
  --p-accent: #7d9bff; --p-accent-ink: #0b1230; --p-action: #f2f2ef; --p-action-ink: #111110;
  --p-inv-bg: #060606; --p-inv-surface: #121211; --p-inv-ink: #f2f2ef; --p-inv-muted: #8a8a85;
  --p-inv-accent: #f2f2ef; --p-inv-accent-ink: #111110; --p-inv-action: #f2f2ef; --p-inv-action-ink: #111110;
  --font-display: "Chivo", system-ui, sans-serif;
  --font-text: "Chivo", system-ui, sans-serif;
  --font-mono: "Chivo Mono", ui-monospace, "SFMono-Regular", Menlo, Consolas, monospace;
  --display-weight: 400; --display-tracking: -0.03em; --display-tracking-xl: -0.04em;
}
html[data-theme="light"] {
  --p-bg: #ffffff; --p-surface: #f5f5f4; --p-ink: #111110; --p-muted: #6d6d68;
  --p-accent: #2456d6; --p-accent-ink: #ffffff; --p-action: #111110; --p-action-ink: #ffffff;
  --p-inv-bg: #111110; --p-inv-surface: #1c1c1a; --p-inv-ink: #fafafa; --p-inv-muted: #a3a39e;
  --p-inv-accent: #fafafa; --p-inv-accent-ink: #111110; --p-inv-action: #fafafa; --p-inv-action-ink: #111110;
}
.doc-page { padding: calc(var(--nav) + 48px) 0 72px; min-height: calc(100vh - var(--nav)); }
.doc-page > .wrap { max-width: 920px; }
.doc-page h1 { font-size: 44px; letter-spacing: var(--display-tracking); margin: 0 0 var(--s-5); }
.doc-page h2 { font-size: 30px; letter-spacing: var(--display-tracking); margin: 48px 0 12px; }
.doc-page h3 { font-size: 21px; margin: 32px 0 8px; }
.doc-page h4 { font-size: 17px; margin: 24px 0 8px; }
.doc-page p, .doc-page li { font-size: 16px; line-height: 1.65; color: var(--c-text); }
.doc-page ul, .doc-page ol { padding-left: 24px; margin: var(--s-3) 0; display: grid; gap: 6px; }
.doc-page a { color: var(--p-accent); text-decoration: underline; text-underline-offset: 3px; }
.doc-page a.link { color: var(--p-accent); }
.doc-page code { font: 400 0.9em var(--font-mono); background: var(--p-surface); padding: 2px 6px; border-radius: 4px; }
.doc-page pre.code-block { margin: var(--s-4) 0; }
.doc-page blockquote { margin: var(--s-4) 0; padding: var(--s-3) var(--s-5); border-left: 3px solid var(--p-accent); background: var(--p-surface); border-radius: 0 var(--r-md) var(--r-md) 0; }
.doc-page hr { border: 0; border-top: 1px solid color-mix(in oklab, var(--p-ink) 12%, transparent); margin: var(--s-7) 0; }
.tbl-wrap { overflow-x: auto; margin: var(--s-4) 0; }
.tbl { width: 100%; border-collapse: collapse; font-size: 14.5px; }
.tbl th, .tbl td { text-align: left; padding: 10px 14px; border-bottom: 1px solid color-mix(in oklab, var(--p-ink) 12%, transparent); vertical-align: top; line-height: 1.5; }
.tbl th { font-weight: 500; }
.tbl td code, .tbl th code { white-space: nowrap; }
.doc-toc { margin: var(--s-6) 0 0; padding: var(--s-5) var(--s-6); background: var(--p-surface); border-radius: var(--r-md); }
.doc-toc p { margin: 0 0 var(--s-2); font-size: 13px; font-weight: 500; }
.doc-toc ul { margin: 0; padding: 0; list-style: none; display: grid; gap: 4px; grid-template-columns: repeat(auto-fill, minmax(220px, 1fr)); font-size: 15px; }
.doc-foot { margin-top: 80px; }
.theme-toggle { display: inline-grid; place-items: center; width: 44px; height: 44px; border: 0; border-radius: var(--r-sm); background: none; color: var(--ink); cursor: pointer; padding: 0; }
.theme-toggle:hover { background: color-mix(in oklab, var(--ink) 8%, transparent); }
.theme-toggle svg { width: 18px; height: 18px; fill: none; stroke: currentColor; stroke-width: 1.6; stroke-linecap: round; stroke-linejoin: round; }
.theme-toggle .ico-sun { display: none; }
html[data-theme="light"] .theme-toggle .ico-sun { display: block; }
html[data-theme="light"] .theme-toggle .ico-moon { display: none; }
</style>
<script>
(function () {
  var t = "dark";
  try { t = localStorage.getItem("tele-theme") || "dark"; } catch (e) {}
  document.documentElement.setAttribute("data-theme", t);
})();
</script>
</head>
<body>
${NAV.replace(/\.\.\//g, up === "../" ? "../" : "").replace(/href="assets\//g, `href="${up}assets/`)}
<main id="top">
  <div class="doc-page"><div class="wrap">
    <p class="t-label"><a href="${up}">tele</a> · docs</p>
    ${bodyHtml}
    <nav class="doc-toc" aria-label="Documentation pages"><p>All docs</p><ul>${links}</ul></nav>
  </div></div>
</main>
${FOOT}
<script>document.documentElement.classList.add('m-enter');setTimeout(()=>document.documentElement.classList.add('m-enter-done'),700)</script>
<script>
document.querySelectorAll("[data-theme-toggle]").forEach(function (b) {
  b.addEventListener("click", function () {
    var t = document.documentElement.getAttribute("data-theme") === "light" ? "dark" : "light";
    document.documentElement.setAttribute("data-theme", t);
    try { localStorage.setItem("tele-theme", t); } catch (e) {}
  });
});
</script>
</body>
</html>
`;
}

fs.rmSync(OUT, { recursive: true, force: true });
fs.mkdirSync(OUT, { recursive: true });

const docLinks = [...PAGES.map(([r, t]) => [r === "README" ? "index" : r, t]), ...EXTRA.map(([r, t]) => [r === "../CONTRIBUTING" ? "../CONTRIBUTING" : r, t])];

let count = 0;
for (const [rel, title] of [...PAGES, ...EXTRA]) {
  const src = path.join(DOCS, `${rel}.md`);
  if (!fs.existsSync(src)) { console.error(`missing: docs/${rel}.md`); continue; }
  const md = fs.readFileSync(src, "utf8").replace(/^---\r?\n[\s\S]*?\r?\n---\r?\n/, "");
  const body = render(md);
  const outRel = rel === "README" ? "index" : rel;
  const file = path.join(OUT, `${outRel}.html`);
  fs.mkdirSync(path.dirname(file), { recursive: true });
  fs.writeFileSync(file, page(outRel, title, body, docLinks));
  count++;
  console.log(`docs/${outRel}.html`);
}
console.log(`${count} pages`);
