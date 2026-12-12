import { defineConfig } from "vite";
import react from "@vitejs/plugin-react";
import { viteSingleFile } from "vite-plugin-singlefile";
import { fileURLToPath } from "node:url";

function preserveMonacoSecuritySuppressions() {
  return {
    name: "preserve-monaco-security-suppressions",
    generateBundle(_options: unknown, bundle: Record<string, { type: string; code?: string }>) {
      const escapedAngleBracket = String.raw`.replace(/\>/gm,"\\>")`;
      for (const output of Object.values(bundle)) {
        if (output.type !== "chunk" || !output.code?.includes(escapedAngleBracket)) continue;
        output.code = output.code.replace(
          escapedAngleBracket,
          `${escapedAngleBracket}// codeql[js/incomplete-string-escaping-or-encoding]\n`,
        );
      }
    },
  };
}

// The dashboard ships as ONE self-contained HTML file: the CLI embeds it via
// include_str! and must not depend on any CDN or static asset server.
export default defineConfig({
  plugins: [react(), viteSingleFile(), preserveMonacoSecuritySuppressions()],
  resolve: {
    alias: { "@": fileURLToPath(new URL("./src", import.meta.url)) },
  },
  build: {
    outDir: "dist",
    // Everything is inlined anyway; keep source maps out of the artifact.
    sourcemap: false,
    chunkSizeWarningLimit: 900,
  },
});
