import { sveltekit } from '@sveltejs/kit/vite'
import tailwindcss from '@tailwindcss/vite'
import adapter from '@sveltejs/adapter-static'
import { vitePreprocess } from '@sveltejs/vite-plugin-svelte'
import { defineConfig } from 'vite'

const backendPort = process.env.PORT ?? '9000'
const backendTarget = `http://127.0.0.1:${backendPort}`

/** Vite dev paths that must stay on the frontend dev server (not proxied to S3). */
const NOT_S3 =
  '^/(?!ui(?:/|$)|@|node_modules/|src/|\\.svelte-kit/|favicon\\.ico|__vite_ping).*'

export default defineConfig({
  plugins: [
    sveltekit({
      preprocess: vitePreprocess(),
      adapter: adapter({
        pages: 'build',
        assets: 'build',
        fallback: '200.html',
        strict: true,
      }),
      paths: {
        base: '/ui',
      },
      alias: {
        $lib: 'src/lib',
      },
    }),
    tailwindcss(),
  ],
  build: {
    // The console's Content-Security-Policy blocks `data:` fonts, so always emit fonts as files.
    assetsInlineLimit: (filePath) => (/\.woff2?$/.test(filePath) ? false : undefined),
  },
  server: {
    proxy: {
      '/api': backendTarget,
      '/healthz': backendTarget,
      '/readyz': backendTarget,
      '/metrics': backendTarget,
      '/iam': backendTarget,
      // Path-style S3 API (ListBuckets, /{bucket}, /{bucket}/{key}, …).
      // Without this, requests like GET /my-bucket hit SvelteKit and return the
      // "did you mean /ui/…?" base-path page instead of S3 XML errors.
      [NOT_S3]: {
        target: backendTarget,
        changeOrigin: true,
      },
    },
  },
})
