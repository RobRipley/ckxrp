import { fileURLToPath } from "node:url";
import { defineConfig, mergeConfig } from "vite";
import appConfig from "../vite.config";

export default defineConfig((env) => {
  if (env.command !== "serve") throw new Error("The offline fixture is a local dev-server entry only.");

  return mergeConfig(appConfig(env), {
    root: fileURLToPath(new URL(".", import.meta.url)),
    define: {
      "import.meta.env.VITE_DFX_NETWORK": JSON.stringify("local"),
      "import.meta.env.VITE_MINTER_ID": JSON.stringify("rrkah-fqaaa-aaaaa-aaaaq-cai"),
      "import.meta.env.VITE_LEDGER_ID": JSON.stringify("ryjl3-tyaaa-aaaaa-aaaba-cai"),
    },
    server: {
      host: "127.0.0.1",
      port: 5186,
      strictPort: true,
      hmr: false,
      fs: { allow: [fileURLToPath(new URL("../..", import.meta.url))] },
    },
  });
});
