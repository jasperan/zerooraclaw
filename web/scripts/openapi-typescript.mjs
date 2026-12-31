#!/usr/bin/env node
import { createRequire, registerHooks } from "node:module";
import path from "node:path";
import { pathToFileURL } from "node:url";

// openapi-typescript 7.x uses the TypeScript 5 JS compiler API; route its
// `typescript` import to the pinned typescript5 alias instead of TypeScript 7.
registerHooks({
  resolve(specifier, context, nextResolve) {
    if (specifier === "typescript") {
      return nextResolve("typescript5", context);
    }
    return nextResolve(specifier, context);
  },
});

const require = createRequire(import.meta.url);
const pkg = require.resolve("openapi-typescript/package.json");
await import(pathToFileURL(path.join(path.dirname(pkg), "bin", "cli.js")).href);
