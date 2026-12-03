import { promises as fs } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import zlib from 'node:zlib';

const SCRIPT_DIR = path.dirname(fileURLToPath(import.meta.url));
const DIST_DIR = path.resolve(SCRIPT_DIR, '../dist');
const LOCALES = ['en', 'zh', 'ja'];
const REQUIRED_HREFLANGS = ['en', 'zh-CN', 'ja', 'x-default'];
const INITIAL_JS_GZIP_LIMIT = 60 * 1024; // 61,440 bytes

const rawBase = (process.env.MARE_DOCS_BASE ?? '/mare').trim();
const normalizedBase = rawBase.replace(/^\/+|\/+$/g, '');
const BASE_PREFIX = normalizedBase ? `/${normalizedBase}` : '';

function fail(message) {
  throw new Error(`check-home-budget: ${message}`);
}

function gzipSize(bufferOrString) {
  return zlib.gzipSync(typeof bufferOrString === 'string' ? Buffer.from(bufferOrString, 'utf8') : bufferOrString).length;
}

function stripBasePrefix(urlPath) {
  if (!BASE_PREFIX) return urlPath;
  if (urlPath === BASE_PREFIX) return '/';
  if (urlPath.startsWith(`${BASE_PREFIX}/`)) return urlPath.slice(BASE_PREFIX.length);
  return urlPath;
}

function resolveDistAsset(urlPath) {
  const rel = stripBasePrefix(urlPath).replace(/^\/+/, '');
  return path.join(DIST_DIR, rel);
}

async function walkHtml(dir) {
  const out = [];
  for (const entry of await fs.readdir(dir, { withFileTypes: true })) {
    const abs = path.join(dir, entry.name);
    if (entry.isDirectory()) {
      out.push(...(await walkHtml(abs)));
    } else if (entry.isFile() && entry.name.endsWith('.html')) {
      out.push(abs);
    }
  }
  return out;
}

async function collectStaticModuleDeps(entryFile, seen = new Set()) {
  if (seen.has(entryFile)) return seen;
  seen.add(entryFile);
  const code = await fs.readFile(entryFile, 'utf8');
  const dir = path.dirname(entryFile);
  // Match static ES imports (not dynamic import(...))
  const staticImportRe = /(?:^|[;\n])\s*import\s+(?:[^'"()]*?\s+from\s+)?["'](\.[^"']+\.js)["']/g;
  for (const match of code.matchAll(staticImportRe)) {
    const depPath = path.resolve(dir, match[1]);
    if (await fs.stat(depPath).then((s) => s.isFile()).catch(() => false)) {
      await collectStaticModuleDeps(depPath, seen);
    }
  }
  return seen;
}

function extractTags(html, tagName) {
  const re = new RegExp(`<${tagName}\\b([^>]*)>`, 'gi');
  return [...html.matchAll(re)].map((m) => m[1]);
}

function getAttr(attrs, name) {
  const re = new RegExp(`(?:^|\\s)${name}\\s*=\\s*(?:"([^"]*)"|'([^']*)'|([^\\s>]+))`, 'i');
  const m = attrs.match(re);
  return m ? (m[1] ?? m[2] ?? m[3] ?? '') : null;
}

function checkNoDoubleSlashOrHardcodedMare(html, fileLabel) {
  const attrRe = /\b(?:href|src|content)=["']([^"']+)["']/gi;
  for (const match of html.matchAll(attrRe)) {
    const val = match[1];
    if (/^(?:https?:)?\/\//i.test(val)) {
      try {
        const u = new URL(val.startsWith('//') ? `https:${val}` : val);
        if (u.pathname.includes('//')) {
          fail(`${fileLabel}: double slash in URL pathname: ${val}`);
        }
        if (BASE_PREFIX === '' && u.hostname !== 'signalridge.github.io' && u.pathname.includes('/mare/')) {
          fail(`${fileLabel}: unexpected hardcoded /mare/ in URL: ${val}`);
        }
      } catch {
        // ignore non-URL meta content
      }
    } else if (val.startsWith('/')) {
      if (val.includes('//')) {
        fail(`${fileLabel}: double slash in relative path: ${val}`);
      }
      if (BASE_PREFIX === '' && (val === '/mare' || val.startsWith('/mare/'))) {
        fail(`${fileLabel}: hardcoded /mare/ path when MARE_DOCS_BASE=/: ${val}`);
      }
    }
  }
}

async function checkHomepage(lang) {
  const htmlPath = path.join(DIST_DIR, lang, 'index.html');
  const html = await fs.readFile(htmlPath, 'utf8');
  const label = `dist/${lang}/index.html`;

  // 1. Measure initial JS (inline scripts + entry module scripts + static deps + modulepreloads).
  const scriptRe = /<script\b([^>]*)>([\s\S]*?)<\/script>/gi;
  let inlineRaw = 0;
  let inlineGz = 0;
  const entryFiles = new Set();

  for (const match of html.matchAll(scriptRe)) {
    const attrs = match[1];
    const body = match[2];
    const src = getAttr(attrs, 'src');
    if (src) {
      entryFiles.add(resolveDistAsset(src));
    } else if (body.trim().length > 0) {
      const buf = Buffer.from(body, 'utf8');
      inlineRaw += buf.length;
      inlineGz += gzipSize(buf);
    }
  }

  for (const linkAttrs of extractTags(html, 'link')) {
    const rel = getAttr(linkAttrs, 'rel');
    const href = getAttr(linkAttrs, 'href');
    if (rel === 'modulepreload' && href && href.endsWith('.js')) {
      entryFiles.add(resolveDistAsset(href));
    }
    if (rel === 'preload' && getAttr(linkAttrs, 'as') === 'font' && href && href.includes('jetbrains-mono')) {
      fail(`${label}: jetbrains-mono font should not be eagerly preloaded on homepage`);
    }
  }

  const allInitialFiles = new Set();
  for (const f of entryFiles) {
    await collectStaticModuleDeps(f, allInitialFiles);
  }

  let moduleRaw = 0;
  let moduleGz = 0;
  const moduleDetails = [];
  for (const file of allInitialFiles) {
    const buf = await fs.readFile(file);
    const gz = gzipSize(buf);
    moduleRaw += buf.length;
    moduleGz += gz;
    moduleDetails.push({ file: path.relative(DIST_DIR, file), raw: buf.length, gz });
  }

  const totalRaw = inlineRaw + moduleRaw;
  const totalGz = inlineGz + moduleGz;

  console.log(
    `[budget] ${label}: initial JS = ${totalRaw} B raw / ${totalGz} B gzip (inline: ${inlineRaw} B raw / ${inlineGz} B gz, modules: ${moduleRaw} B raw / ${moduleGz} B gz; limit: ${INITIAL_JS_GZIP_LIMIT} B gzip)`,
  );
  for (const item of moduleDetails) {
    console.log(`         - ${item.file}: ${item.raw} B raw / ${item.gz} B gz`);
  }

  if (totalGz > INITIAL_JS_GZIP_LIMIT) {
    fail(`${label}: initial JS gzip (${totalGz} B) exceeds budget (${INITIAL_JS_GZIP_LIMIT} B)`);
  }

  // 2. Static-first HTML completeness.
  if (!/<h1\b/i.test(html) || !/<h2\b/i.test(html)) {
    fail(`${label}: missing static <h1> or <h2> heading`);
  }
  if (!html.includes('class="btn-primary"') || !html.includes(`${BASE_PREFIX}/${lang}/get-started/quickstart/`)) {
    fail(`${label}: missing primary CTA link`);
  }
  if (!html.includes('mare-svg-arch') || !/<svg\b/i.test(html)) {
    fail(`${label}: missing inline architecture SVG diagram`);
  }
  if (!html.includes('poster.webp') || !html.includes('width="1084"') || !html.includes('height="612"')) {
    fail(`${label}: missing static hero poster.webp with explicit 1084x612 dimensions`);
  }

  // 3. SEO: hreflang + per-locale og:image.
  checkSeoMeta(html, lang, label);
  checkNoDoubleSlashOrHardcodedMare(html, label);

  // 4. Reduced-motion support in homepage CSS & JS.
  if (!html.includes('prefers-reduced-motion')) {
    fail(`${label}: missing prefers-reduced-motion handling in built homepage HTML/CSS/JS`);
  }
}

function checkSeoMeta(html, lang, label) {
  const linkTags = extractTags(html, 'link');
  const hreflangs = new Set();
  for (const attrs of linkTags) {
    if (getAttr(attrs, 'rel') === 'alternate') {
      const hl = getAttr(attrs, 'hreflang');
      const href = getAttr(attrs, 'href');
      if (hl && href) hreflangs.add(hl);
    }
  }
  for (const req of REQUIRED_HREFLANGS) {
    if (!hreflangs.has(req)) {
      fail(`${label}: missing <link rel="alternate" hreflang="${req}">`);
    }
  }

  const metaTags = extractTags(html, 'meta');
  let ogImage = null;
  for (const attrs of metaTags) {
    if (getAttr(attrs, 'property') === 'og:image') {
      ogImage = getAttr(attrs, 'content');
      break;
    }
  }
  if (!ogImage) {
    fail(`${label}: missing <meta property="og:image">`);
  }
  const parsed = new URL(ogImage, 'https://example.invalid');
  const expectedPath = `${BASE_PREFIX}/og/${lang}.png`;
  if (parsed.pathname !== expectedPath) {
    fail(`${label}: og:image pathname "${parsed.pathname}" does not match expected "${expectedPath}"`);
  }
}

async function main() {
  if (!(await fs.stat(DIST_DIR).then((s) => s.isDirectory()).catch(() => false))) {
    fail(`dist directory not found at ${DIST_DIR}`);
  }

  // Verify OG PNGs exist in dist/og/*.png.
  for (const lang of LOCALES) {
    const ogPng = path.join(DIST_DIR, 'og', `${lang}.png`);
    const stat = await fs.stat(ogPng).catch(() => null);
    if (!stat || !stat.isFile() || stat.size === 0) {
      fail(`missing or empty built OG image: dist/og/${lang}.png`);
    }
  }

  // Check homepages.
  for (const lang of LOCALES) {
    await checkHomepage(lang);
  }

  // Report total JS chunks in dist/_astro/.
  const astroDir = path.join(DIST_DIR, '_astro');
  const astroEntries = await fs.readdir(astroDir).catch(() => []);
  let totalChunksRaw = 0;
  let totalChunksGz = 0;
  let cssHasReducedMotion = false;
  let jsHasReducedMotion = false;

  for (const name of astroEntries) {
    const abs = path.join(astroDir, name);
    if (name.endsWith('.js')) {
      const buf = await fs.readFile(abs);
      totalChunksRaw += buf.length;
      totalChunksGz += gzipSize(buf);
      if (buf.toString('utf8').includes('prefers-reduced-motion')) {
        jsHasReducedMotion = true;
      }
    } else if (name.endsWith('.css')) {
      const text = await fs.readFile(abs, 'utf8');
      if (text.includes('prefers-reduced-motion')) {
        cssHasReducedMotion = true;
      }
    }
  }

  console.log(
    `[chunks] dist/_astro/*.js total = ${totalChunksRaw} B raw / ${totalChunksGz} B gzip (${astroEntries.filter((n) => n.endsWith('.js')).length} chunks)`,
  );

  if (!cssHasReducedMotion) {
    fail('built CSS in dist/_astro/*.css is missing prefers-reduced-motion handling');
  }
  if (!jsHasReducedMotion) {
    fail('built JS in dist/_astro/*.js is missing prefers-reduced-motion handling');
  }

  // Check all HTML files in dist/ for canvas aria-hidden="true" and Starlight page SEO.
  const allHtml = await walkHtml(DIST_DIR);
  let starlightCount = 0;
  let canvasCount = 0;

  for (const file of allHtml) {
    const rel = path.relative(DIST_DIR, file).split(path.sep).join('/');
    const html = await fs.readFile(file, 'utf8');

    for (const attrs of extractTags(html, 'canvas')) {
      canvasCount++;
      if (getAttr(attrs, 'aria-hidden') !== 'true') {
        fail(`${rel}: <canvas> missing aria-hidden="true"`);
      }
    }

    const localeMatch = rel.match(/^(en|zh|ja)\/(.+)\.html$/);
    if (localeMatch && rel !== `${localeMatch[1]}/index.html`) {
      starlightCount++;
      checkSeoMeta(html, localeMatch[1], `dist/${rel}`);
      checkNoDoubleSlashOrHardcodedMare(html, `dist/${rel}`);
    }
  }

  console.log(
    `[audit] verified ${starlightCount} Starlight doc pages, ${canvasCount} <canvas aria-hidden="true"> elements, and 3 OG images (base="${BASE_PREFIX || '/'}").`,
  );
}

main().catch((err) => {
  console.error(err.message || err);
  process.exit(1);
});
