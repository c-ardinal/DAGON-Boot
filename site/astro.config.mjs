// The DAGON documentation site, published at <site>/doc beside the Console demo at <site>/demo.
// SITE_URL (the Pages address, e.g. https://<owner>.github.io/<repo>) comes from the Pages workflow;
// without it the site builds for http://127.0.0.1:4321 (local preview).
// DOCS_VERSION (x.y.z) builds a release's documentation for <site>/v<x.y.z>/doc instead of the latest's;
// DOCS_VERSIONS names versions.json, the releases the version list in the header offers
// (site/scripts/versions.py, which also builds each release).
import { readFileSync } from 'node:fs';
import { defineConfig } from 'astro/config';
import { unified } from '@astrojs/markdown-remark';
import starlight from '@astrojs/starlight';
import starlightLinksValidator from 'starlight-links-validator';

const url = new URL(process.env.SITE_URL ?? 'http://127.0.0.1:4321');
const root = url.pathname.replace(/\/$/, '');
const version = process.env.DOCS_VERSION ?? '';
const here = version ? `/v${version}` : '';
const base = `${root}${here}/doc`;
const versions = process.env.DOCS_VERSIONS ? JSON.parse(readFileSync(process.env.DOCS_VERSIONS, 'utf-8')).versions : [];

/**
 * Content links are written from the docs root (`/reference/boards/`), and `~/demo/` names the Console demo
 * beside the docs; the published address adds where the site lives. Every version links the one demo, the latest's.
 */
function linksFromBase() {
  const walk = (node) => {
    if (node.type === 'link' && node.url.startsWith('~/')) node.url = `${root}/${node.url.slice(2)}`;
    else if (node.type === 'link' && node.url.startsWith('/') && !node.url.startsWith(`${base}/`)) node.url = `${base}${node.url}`;
    node.children?.forEach(walk);
  };
  return walk;
}

export default defineConfig({
  site: url.origin,
  base,
  trailingSlash: 'always',
  outDir: `./dist${here}/doc`,
  // For the version list (src/components/LanguageSelect.astro).
  vite: { define: { __DOCS__: JSON.stringify({ root, version, versions }) } },
  markdown: { processor: unified({ remarkPlugins: [linksFromBase] }) },
  integrations: [
    starlight({
      title: 'DAGON',
      // Japanese is the default, at the root; English is under /en/.
      defaultLocale: 'root',
      locales: {
        root: { label: '日本語', lang: 'ja' },
        en: { label: 'English', lang: 'en' },
      },
      // The language list, then the version list.
      components: { LanguageSelect: './src/components/LanguageSelect.astro' },
      social: [{ icon: 'github', label: 'GitHub', href: 'https://github.com/c-ardinal/DAGON-Boot' }],
      sidebar: [
        { label: '入門', translations: { en: 'Getting started' }, items: [{ autogenerate: { directory: 'getting-started' } }] },
        { label: '手順', translations: { en: 'How-to guides' }, items: [{ autogenerate: { directory: 'how-to' } }] },
        { label: '構造', translations: { en: 'Explanation' }, items: [{ autogenerate: { directory: 'explanation' } }] },
        { label: 'リファレンス', translations: { en: 'Reference' }, items: [{ autogenerate: { directory: 'reference' } }] },
      ],
      plugins: [
        starlightLinksValidator({
          // Every page has both languages; a link may still name a page through the fallback.
          errorOnFallbackPages: false,
          // The Rust API pages are rustdoc's, copied in beside the site after it is built.
          // The demo is the Console's own build, beside the docs.
          exclude: [`${base}/api/**`, `${root}/demo/`],
        }),
      ],
    }),
  ],
});
