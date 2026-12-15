import { defineConfig } from 'vitepress'

// `bun run export` (DOCS_EXPORT=1, then export.ts) builds the docs to hand
// round instead, in .vitepress/export (CI uploads it as an artifact, zipped):
// pages to open from disk, with no server: plain pages (VitePress's MPA mode:
// no client-side routing, which goes by the address and finds no page at a
// file:// one), linked as .html files, their addresses made relative after.
// Without what needs the client side: dark mode and the page's outline.
const EXPORT = process.env.DOCS_EXPORT === '1'

// https://vitepress.dev/reference/site-config
export default defineConfig({
  title: "Porter",
  description: "3D Tiles streaming service",
  base: EXPORT ? '/' : '/porter/',
  outDir: EXPORT ? '.vitepress/export' : '.vitepress/dist',
  mpa: EXPORT,
  // Exported, light only: switching needs the client side
  appearance: !EXPORT,
  ignoreDeadLinks: true,
  themeConfig: {
    // https://vitepress.dev/reference/default-theme-config
    nav: [
      { text: 'Home', link: '/' },
      { text: 'Guide', link: '/guide/what-is-porter' },
      { text: 'API reference', link: '/api/layers' },
    ],

    sidebar: [
      {
        text: 'Guide',
        items: [
          { text: 'What is Porter?', link: '/guide/what-is-porter' },
          { text: 'Usage', link: '/guide/usage' },
          { text: 'Layer definitions', link: '/guide/layer-definitions' },
          { text: 'How it works', link: '/guide/how-it-works' },
          { text: 'Metrics', link: '/guide/metrics' },
        ],
      },
      {
        text: 'API reference',
        items: [
          { text: 'Discover layers', link: '/api/layers' },
          { text: '3D Tiles', link: '/api/3d-tiles' },
          { text: 'WMTS Simple imagery', link: '/api/wmts-simple-imagery' },
          { text: 'Mapzen Terrarium elevation', link: '/api/mapzen-terrarium-elevation' },
          { text: 'OGC API - Features', link: '/api/ogc-api-features' },
          { text: 'Vector tiles (PMTiles)', link: '/api/vector-tiles' },
          { text: 'Overlays', link: '/api/overlays' },
          { text: 'Package downloads', link: '/api/downloads' },
        ]
      }
    ],

    socialLinks: [
      { icon: 'github', link: 'https://github.com/mappend-io/porter' },
    ],
  },
})
