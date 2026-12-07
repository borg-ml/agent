// Metro resolves @borg/client to the workspace source (it imports ../../../proto/gen/ts by
// relative path, so a copied node_modules package would not resolve) and watches it for edits.
const path = require("node:path");
const { getDefaultConfig } = require("expo/metro-config");

const config = getDefaultConfig(__dirname);
const repoRoot = path.resolve(__dirname, "..");
const clientEntry = path.join(repoRoot, "packages/borg-client-ts/src/index.ts");

config.watchFolders = [
  ...new Set([...(config.watchFolders ?? []), path.join(repoRoot, "packages/borg-client-ts"), path.join(repoRoot, "proto/gen/ts")]),
];
config.resolver.nodeModulesPaths = [path.join(__dirname, "node_modules")];
const upstream = config.resolver.resolveRequest;
config.resolver.resolveRequest = (context, moduleName, platform) =>
  moduleName === "@borg/client"
    ? { type: "sourceFile", filePath: clientEntry }
    : (upstream ?? context.resolveRequest)(context, moduleName, platform);

module.exports = config;
