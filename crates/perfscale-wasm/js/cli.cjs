#!/usr/bin/env node
// perfscale-wasm CLI shim (nodejs target):
//   perfscale-wasm run -f test.yaml -c config.yaml [--quiet] [-i name=value]…
// Same flags and output routing as `perfscale run` for the native engine.
// `host.cjs` installs the Node host bridge (fs, insecure HTTP, `ws` sockets).
"use strict";
const fs = require("fs");
const path = require("path");

require(path.join(__dirname, "host.cjs")).install();

const wasm = require(path.join(__dirname, "perfscale_wasm.js"));

function usage(code) {
  (code ? process.stderr : process.stdout).write(
    "usage: perfscale-wasm run -f <test.yaml> -c <config.yaml> [--quiet] [--allow-remote-import] [-i name=value]...\n" +
      "       perfscale-wasm validate -f <test.yaml>\n" +
      "       perfscale-wasm --version\n",
  );
  process.exit(code);
}

async function main(argv) {
  if (argv[0] === "--version" || argv[0] === "-V") {
    console.log(`perfscale-wasm ${wasm.version()}`);
    return 0;
  }
  const cmd = argv.shift();
  if (cmd !== "run" && cmd !== "validate") usage(cmd ? 2 : 0);
  let file, config;
  const opts = { quiet: false, allowRemoteImport: false, inputs: {} };
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    if (a === "-f" || a === "--file") file = argv[++i];
    else if (a === "-c" || a === "--config") config = argv[++i];
    else if (a === "-q" || a === "--quiet") opts.quiet = true;
    else if (a === "--allow-remote-import") opts.allowRemoteImport = true;
    else if (a === "-i" || a === "--input") {
      const kv = argv[++i] || "";
      const eq = kv.indexOf("=");
      if (eq <= 0) usage(2);
      opts.inputs[kv.slice(0, eq)] = kv.slice(eq + 1);
    } else if (a === "-h" || a === "--help") usage(0);
    else usage(2);
  }
  if (!file) usage(2);
  if (cmd === "validate") {
    console.log(`ok: ${wasm.validate(fs.readFileSync(file, "utf8"))} step(s)`);
    return 0;
  }
  if (!config) usage(2);
  return wasm.runFiles(file, config, opts);
}

main(process.argv.slice(2)).then(
  (code) => process.exit(code || 0),
  (e) => {
    console.error(`error: ${e && e.message ? e.message : e}`);
    process.exit(1);
  },
);
