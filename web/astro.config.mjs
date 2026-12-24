import sitemap from '@astrojs/sitemap';
import { defineConfig } from 'astro/config';

// Vercel sets VERCEL_PROJECT_PRODUCTION_URL at build time. SITE_URL overrides it, for a custom domain.
const vercel = process.env.VERCEL_PROJECT_PRODUCTION_URL;

export default defineConfig({
  site: process.env.SITE_URL ?? (vercel ? `https://${vercel}` : 'http://localhost:4321'),
  integrations: [sitemap()],
});
