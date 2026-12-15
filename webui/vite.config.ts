import { defineConfig, type Plugin } from "vite";
import { svelte } from "@sveltejs/vite-plugin-svelte";
import tailwindcss from "@tailwindcss/vite";
import { viteSingleFile } from "vite-plugin-singlefile";
import path from "node:path";

/** Strips whitespace/comments from the outer HTML shell without touching inline <script>/<style>. */
function minifyHtmlShell(): Plugin {
  return {
    name: "anymount-minify-html-shell",
    transformIndexHtml: {
      order: "post",
      handler(html) {
        const preserved: string[] = [];
        const tokenized = html.replace(/<(script|style)\b[^>]*>[\s\S]*?<\/\1>/gi, (m) => {
          preserved.push(m);
          return `\u0000BLOCK_${preserved.length - 1}\u0000`;
        });
        const compact = tokenized
          .replace(/<!--[\s\S]*?-->/g, "")
          .replace(/>\s+</g, "><")
          .trim();
        return compact.replace(/\u0000BLOCK_(\d+)\u0000/g, (_, idx) => preserved[Number(idx)]);
      },
    },
  };
}

export default defineConfig({
  plugins: [tailwindcss(), svelte(), viteSingleFile(), minifyHtmlShell()],
  resolve: {
    alias: {
      $lib: path.resolve("./src/lib"),
    },
  },
  server: {
    port: 5173,
    proxy: {
      "/api": {
        target: "http://127.0.0.1:17890",
        changeOrigin: false,
      },
      "/favicon.svg": {
        target: "http://127.0.0.1:17890",
        changeOrigin: false,
      },
    },
  },
  build: {
    target: "es2022",
    minify: "esbuild",
    cssMinify: "esbuild",
    assetsInlineLimit: 100_000_000,
    reportCompressedSize: true,
    outDir: "dist",
    emptyOutDir: true,
  },
});
