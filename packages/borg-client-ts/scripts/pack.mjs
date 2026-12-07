#!/usr/bin/env bun
// Builds a self-contained @borg/client tarball (ESM dist/index.js + dist/**/*.d.ts)
// with proto/gen/ts/borg_proto.ts inlined so downstream repos (like ../borg) can
// consume @borg/client without relative paths outside the package or TS-extension hacks.
import { cpSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { spawnSync } from "node:child_process";

const pkgRoot = path.resolve(import.meta.dir, "..");
const repoRoot = path.resolve(pkgRoot, "../..");
const protoSrc = path.join(repoRoot, "proto/gen/ts/borg_proto.ts");
const outArg = process.argv[2];

const stage = mkdtempSync(path.join(tmpdir(), "borg-client-pack-"));
try {
  const srcStage = path.join(stage, "src");
  cpSync(path.join(pkgRoot, "src"), srcStage, { recursive: true });
  mkdirSync(path.join(srcStage, "gen"), { recursive: true });
  cpSync(protoSrc, path.join(srcStage, "gen/borg_proto.ts"));

  // Rewrite ../../../proto/gen/ts/borg_proto.ts -> ./gen/borg_proto.ts
  const protoTsPath = path.join(srcStage, "proto.ts");
  const protoTs = readFileSync(protoTsPath, "utf8").replaceAll(
    "../../../proto/gen/ts/borg_proto.ts",
    "./gen/borg_proto.ts",
  );
  writeFileSync(protoTsPath, protoTs);

  // Strip .ts extensions from local relative imports inside staged src/ so
  // emitted .d.ts files work cleanly in TS 5.x without allowImportingTsExtensions.
  const entries = new Bun.Glob("**/*.ts").scanSync({ cwd: srcStage });
  for (const rel of entries) {
    const abs = path.join(srcStage, rel);
    const before = readFileSync(abs, "utf8");
    const after = before.replace(
      /(from\s+["'])(\.\.?\/[^"']+)\.ts(["'])/g,
      "$1$2$3",
    );
    if (after !== before) writeFileSync(abs, after);
  }

  // Symlink node_modules for tsc + bun build resolution.
  const run = (cmd, cwd) => {
    const res = spawnSync(cmd[0], cmd.slice(1), { cwd, stdio: "pipe", encoding: "utf8" });
    if (res.status !== 0) {
      throw new Error(`Command failed (${cmd.join(" ")}):\n${res.stdout}\n${res.stderr}`);
    }
    return res.stdout;
  };
  run(["ln", "-s", path.join(pkgRoot, "node_modules"), path.join(stage, "node_modules")], stage);

  // 1. Bundle browser-safe ESM runtime into dist/index.js
  run(
    [
      "bun",
      "build",
      "src/index.ts",
      "--outdir",
      "dist",
      "--target",
      "browser",
      "--format",
      "esm",
      "--packages=external",
    ],
    stage,
  );

  // Guard strict production CSP: no eval, new Function, or node:* imports in dist/index.js
  const bundle = readFileSync(path.join(stage, "dist/index.js"), "utf8");
  for (const forbidden of [/\beval\s*\(/, /\bnew\s+Function\b/, /from\s+["']node:/]) {
    if (forbidden.test(bundle)) {
      throw new Error(`CSP/browser guard failed in dist/index.js: matched ${forbidden}`);
    }
  }

  // 2. Emit TypeScript declarations into dist/
  writeFileSync(
    path.join(stage, "tsconfig.build.json"),
    JSON.stringify(
      {
        compilerOptions: {
          target: "ES2022",
          module: "ESNext",
          moduleResolution: "Bundler",
          lib: ["ES2022", "DOM", "WebWorker"],
          strict: true,
          noUncheckedIndexedAccess: true,
          exactOptionalPropertyTypes: true,
          noImplicitOverride: true,
          noFallthroughCasesInSwitch: true,
          isolatedModules: true,
          verbatimModuleSyntax: true,
          skipLibCheck: true,
          declaration: true,
          emitDeclarationOnly: true,
          rootDir: "src",
          outDir: "dist",
          types: [],
        },
        include: ["src"],
      },
      null,
      2,
    ),
  );
  run([path.join(pkgRoot, "node_modules/.bin/tsc"), "-p", "tsconfig.build.json"], stage);

  // 3. Emit publishable package.json pointing at dist/
  const rawPkg = JSON.parse(readFileSync(path.join(pkgRoot, "package.json"), "utf8"));
  const pubPkg = {
    name: rawPkg.name,
    version: rawPkg.version,
    type: "module",
    description: rawPkg.description,
    main: "./dist/index.js",
    types: "./dist/index.d.ts",
    exports: {
      ".": {
        types: "./dist/index.d.ts",
        default: "./dist/index.js",
      },
    },
    files: ["dist", "README.md"],
    sideEffects: false,
    dependencies: rawPkg.dependencies,
  };
  writeFileSync(path.join(stage, "package.json"), JSON.stringify(pubPkg, null, 2) + "\n");
  cpSync(path.join(pkgRoot, "README.md"), path.join(stage, "README.md"));

  // Remove symlinked node_modules before packing
  rmSync(path.join(stage, "node_modules"));
  const destDir = outArg ? path.dirname(path.resolve(outArg)) : pkgRoot;
  mkdirSync(destDir, { recursive: true });
  const packedName = run(["bun", "pm", "pack", "--destination", destDir, "--quiet"], stage).trim().split("\n").pop();
  const packedPath = path.isAbsolute(packedName) ? packedName : path.join(destDir, packedName);
  const finalPath = outArg ? path.resolve(outArg) : packedPath;
  if (finalPath !== packedPath) {
    cpSync(packedPath, finalPath);
    rmSync(packedPath);
  }
  console.log(finalPath);
} finally {
  rmSync(stage, { recursive: true, force: true });
}
