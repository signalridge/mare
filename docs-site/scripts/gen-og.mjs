import { promises as fs } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import sharp from 'sharp';

const SCRIPT_DIR = path.dirname(fileURLToPath(import.meta.url));
const PUBLIC_OG_DIR = path.resolve(SCRIPT_DIR, '../public/og');

const LOCALE_CARDS = [
  {
    lang: 'en',
    badge: 'EN · DOCUMENTATION',
    kicker: 'LUNAR DUSK ARCHITECTURE',
    headlineTop: 'A hyperextensible',
    headlineAccent: 'agent harness.',
    sub: 'Rust process isolation & durable store · Lua 5.5 Cordis plugins',
    route: '/en/',
  },
  {
    lang: 'zh',
    badge: 'ZH-CN · DOCUMENTATION',
    kicker: 'LUNAR DUSK ARCHITECTURE',
    headlineTop: 'A hyperextensible',
    headlineAccent: 'agent harness.',
    sub: 'Rust process isolation & durable store · Lua 5.5 Cordis plugins',
    route: '/zh/',
  },
  {
    lang: 'ja',
    badge: 'JA · DOCUMENTATION',
    kicker: 'LUNAR DUSK ARCHITECTURE',
    headlineTop: 'A hyperextensible',
    headlineAccent: 'agent harness.',
    sub: 'Rust process isolation & durable store · Lua 5.5 Cordis plugins',
    route: '/ja/',
  },
];

// Exact paths from docs/assets/brand/mare-wordmark-dark.svg (viewBox 0 0 192 48).
const WORDMARK_ECHO_D =
  'M12 12h8v4h-8zM40 12h8v4h-8zM56 12h4v4h-4zM68 12h20v4h-20zM100 12h4v4h-4zM120 12h12v4h-12zM140 12h4v4h-4zM152 12h20v4h-20zM180 12h4v4h-4zM12 16h4v4h-4zM32 16h12v4h-12zM56 16h4v4h-4zM100 16h4v4h-4zM116 16h8v4h-8zM136 16h8v4h-8zM152 16h4v4h-4zM180 16h4v4h-4zM12 20h4v4h-4zM32 20h4v4h-4zM56 20h4v4h-4zM100 20h4v4h-4zM116 20h4v4h-4zM180 20h4v4h-4zM12 24h4v4h-4zM32 24h4v4h-4zM56 24h4v4h-4zM72 24h16v4h-16zM100 24h4v4h-4zM116 24h4v4h-4zM180 24h4v4h-4zM12 28h4v4h-4zM32 28h4v4h-4zM56 28h4v4h-4zM72 28h4v4h-4zM100 28h4v4h-4zM116 28h4v4h-4zM152 28h32v4h-32zM12 32h4v4h-4zM32 32h4v4h-4zM56 32h4v4h-4zM100 32h4v4h-4zM116 32h4v4h-4zM152 32h4v4h-4zM12 36h4v4h-4zM32 36h4v4h-4zM56 36h4v4h-4zM88 36h4v4h-4zM116 36h4v4h-4zM180 36h4v4h-4zM12 40h4v4h-4zM32 40h4v4h-4zM56 40h4v4h-4zM72 40h20v4h-20zM104 40h4v4h-4zM116 40h4v4h-4zM176 40h8v4h-8z';
const WORDMARK_FG_D =
  'M8 4h16v4h-16zM36 4h16v4h-16zM68 4h28v4h-28zM108 4h8v4h-8zM120 4h16v4h-16zM148 4h28v4h-28zM4 8h24v4h-24zM32 8h24v4h-24zM64 8h36v4h-36zM108 8h32v4h-32zM144 8h36v4h-36zM4 12h8v4h-8zM20 12h20v4h-20zM48 12h8v4h-8zM88 12h12v4h-12zM108 12h12v4h-12zM132 12h8v4h-8zM144 12h8v4h-8zM172 12h8v4h-8zM4 16h8v4h-8zM24 16h8v4h-8zM48 16h8v4h-8zM68 16h32v4h-32zM108 16h8v4h-8zM144 16h8v4h-8zM172 16h8v4h-8zM4 20h8v4h-8zM24 20h8v4h-8zM48 20h8v4h-8zM64 20h36v4h-36zM108 20h8v4h-8zM144 20h36v4h-36zM4 24h8v4h-8zM24 24h8v4h-8zM48 24h8v4h-8zM64 24h8v4h-8zM88 24h12v4h-12zM108 24h8v4h-8zM144 24h36v4h-36zM4 28h8v4h-8zM24 28h8v4h-8zM48 28h8v4h-8zM64 28h8v4h-8zM88 28h12v4h-12zM108 28h8v4h-8zM144 28h8v4h-8zM4 32h8v4h-8zM24 32h8v4h-8zM48 32h8v4h-8zM64 32h36v4h-36zM108 32h8v4h-8zM144 32h8v4h-8zM172 32h8v4h-8zM4 36h8v4h-8zM24 36h8v4h-8zM48 36h8v4h-8zM68 36h20v4h-20zM92 36h12v4h-12zM108 36h8v4h-8zM144 36h36v4h-36zM4 40h8v4h-8zM24 40h8v4h-8zM48 40h8v4h-8zM96 40h8v4h-8zM108 40h8v4h-8zM148 40h28v4h-28z';

function escapeXml(value) {
  return value
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
    .replace(/"/g, '&quot;');
}

function buildDotGrid() {
  const dots = [];
  for (let x = 72; x <= 1128; x += 44) {
    for (let y = 72; y <= 558; y += 44) {
      const accent = (x + y) % 176 === 0;
      dots.push(
        `<circle cx="${x}" cy="${y}" r="${accent ? 1.5 : 1}" fill="${accent ? '#7f83f5' : '#8d92b0'}" fill-opacity="${accent ? 0.24 : 0.12}" />`,
      );
    }
  }
  return dots.join('');
}

const DOT_GRID = buildDotGrid();

function renderCardSvg(card) {
  return `<svg xmlns="http://www.w3.org/2000/svg" width="1200" height="630" viewBox="0 0 1200 630">
  <defs>
    <radialGradient id="glow-violet" cx="28%" cy="14%" r="65%">
      <stop offset="0%" stop-color="#7f83f5" stop-opacity="0.28" />
      <stop offset="65%" stop-color="#7f83f5" stop-opacity="0.04" />
      <stop offset="100%" stop-color="#0e0f17" stop-opacity="0" />
    </radialGradient>
    <radialGradient id="glow-coral" cx="84%" cy="18%" r="52%">
      <stop offset="0%" stop-color="#f59d88" stop-opacity="0.18" />
      <stop offset="65%" stop-color="#f59d88" stop-opacity="0.03" />
      <stop offset="100%" stop-color="#0e0f17" stop-opacity="0" />
    </radialGradient>
    <linearGradient id="orb-grad" x1="0.15" y1="0.1" x2="0.85" y2="0.95">
      <stop offset="0%" stop-color="#b3b6ff" />
      <stop offset="100%" stop-color="#7377f0" />
    </linearGradient>
    <clipPath id="orb-clip">
      <circle cx="20" cy="20" r="17" />
    </clipPath>
    <linearGradient id="fiber-line" x1="0" y1="0" x2="1" y2="0">
      <stop offset="0%" stop-color="#f59d88" stop-opacity="0.7" />
      <stop offset="50%" stop-color="#a5a9ff" stop-opacity="0.9" />
      <stop offset="100%" stop-color="#7f83f5" stop-opacity="0.4" />
    </linearGradient>
  </defs>

  <rect width="1200" height="630" fill="#0e0f17" />
  <rect width="1200" height="630" fill="url(#glow-violet)" />
  <rect width="1200" height="630" fill="url(#glow-coral)" />
  ${DOT_GRID}

  <!-- Outer card frame -->
  <rect x="36" y="36" width="1128" height="558" rx="22" fill="#131521" fill-opacity="0.72" stroke="#25273a" stroke-width="1.5" />

  <!-- Top bar: lunar mark + pixel wordmark + locale badge -->
  <g transform="translate(84, 82) scale(1.35)">
    <circle cx="20" cy="20" r="17" fill="url(#orb-grad)" />
    <g clip-path="url(#orb-clip)" fill="#4e51cf" fill-opacity="0.78">
      <path d="M9.5 3.5c5-2.2 11 .3 12.6 5 .9 2.7 3.8 3.2 6.3 4.4 4.2 2 5.6 6.8 3.2 10.3-2.2 3.2-6.8 3.9-10.2 1.9-2.6-1.5-3.6-4.3-6.6-5.2-3.4-1-7.4-.6-9.9-3.6C1.6 12.3 4.5 5.7 9.5 3.5z" />
    </g>
    <circle cx="14.2" cy="28.6" r="3.4" fill="#ffa38f" />
  </g>
  <g transform="translate(158, 86) scale(1.05)" shape-rendering="crispEdges">
    <path fill="#ffa38f" d="${WORDMARK_ECHO_D}" />
    <path fill="#a0a4ff" d="${WORDMARK_FG_D}" />
  </g>

  <g transform="translate(846, 86)">
    <rect x="0" y="0" width="270" height="40" rx="20" fill="#171927" stroke="#2e3250" stroke-width="1.2" />
    <circle cx="22" cy="20" r="5" fill="#ffa38f" />
    <text x="40" y="25" font-family="DejaVu Sans Mono, monospace" font-size="14" font-weight="700" fill="#dfe3f5" letter-spacing="0.8">${escapeXml(card.badge)}</text>
  </g>

  <!-- Kicker -->
  <text x="88" y="206" font-family="DejaVu Sans Mono, monospace" font-size="15" font-weight="700" fill="#f59d88" letter-spacing="2.4">${escapeXml(card.kicker)}</text>

  <!-- Main headline -->
  <text x="86" y="286" font-family="DejaVu Sans, sans-serif" font-size="68" font-weight="700" fill="#f3f4fb" letter-spacing="-1.5">${escapeXml(card.headlineTop)}</text>
  <text x="86" y="366" font-family="DejaVu Sans, sans-serif" font-size="68" font-weight="700" fill="#a5a9ff" letter-spacing="-1.5">${escapeXml(card.headlineAccent)}</text>

  <!-- Subtitle -->
  <text x="88" y="424" font-family="DejaVu Sans, sans-serif" font-size="23" fill="#b2b7d1">${escapeXml(card.sub)}</text>

  <!-- Divider fiber bridge -->
  <line x1="88" y1="468" x2="1112" y2="468" stroke="url(#fiber-line)" stroke-width="1.5" />

  <!-- Architecture pills + route footer -->
  <g transform="translate(88, 494)">
    <rect x="0" y="0" width="212" height="52" rx="10" fill="#171927" stroke="#f59d88" stroke-opacity="0.45" stroke-width="1.2" />
    <text x="18" y="22" font-family="DejaVu Sans, sans-serif" font-size="15" font-weight="700" fill="#f59d88">Rust Core</text>
    <text x="18" y="40" font-family="DejaVu Sans Mono, monospace" font-size="12" fill="#8d92b0">Sandbox · JSONL · TUI</text>

    <rect x="232" y="0" width="232" height="52" rx="10" fill="#171927" stroke="#a5a9ff" stroke-opacity="0.45" stroke-width="1.2" />
    <text x="250" y="22" font-family="DejaVu Sans, sans-serif" font-size="15" font-weight="700" fill="#a5a9ff">Lua 5.5 Plugins</text>
    <text x="250" y="40" font-family="DejaVu Sans Mono, monospace" font-size="12" fill="#8d92b0">Cordis · override = true</text>

    <rect x="484" y="0" width="236" height="52" rx="10" fill="#171927" stroke="#2e3250" stroke-width="1.2" />
    <text x="502" y="22" font-family="DejaVu Sans, sans-serif" font-size="15" font-weight="700" fill="#f3f4fb">Five Frontends</text>
    <text x="502" y="40" font-family="DejaVu Sans Mono, monospace" font-size="12" fill="#8d92b0">TUI · CLI · ACP · RPC · Web</text>

    <text x="1024" y="22" text-anchor="end" font-family="DejaVu Sans Mono, monospace" font-size="14" fill="#8d92b0">signalridge/mare</text>
    <text x="1024" y="42" text-anchor="end" font-family="DejaVu Sans Mono, monospace" font-size="14" font-weight="700" fill="#a5a9ff">${escapeXml(card.route)}</text>
  </g>
</svg>`;
}

export async function generateOgImages() {
  await fs.mkdir(PUBLIC_OG_DIR, { recursive: true });
  const generated = [];
  for (const card of LOCALE_CARDS) {
    const svg = renderCardSvg(card);
    const outPath = path.join(PUBLIC_OG_DIR, `${card.lang}.png`);
    await sharp(Buffer.from(svg, 'utf8'))
      .resize(1200, 630)
      .png({ compressionLevel: 9, palette: false })
      .toFile(outPath);
    generated.push(outPath);
  }
  return generated;
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const files = await generateOgImages();
  console.log(`gen-og: generated ${files.length} images (${files.map((f) => path.basename(f)).join(', ')})`);
}
