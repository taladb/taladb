#!/usr/bin/env node
import { execFileSync } from "child_process";
import { readFileSync, writeFileSync } from "fs";
import { resolve, dirname } from "path";
import { fileURLToPath } from "url";

const __dirname = dirname(fileURLToPath(import.meta.url));
const root = resolve(__dirname, "..");

const rootPkg = JSON.parse(readFileSync(resolve(root, "package.json"), "utf8"));
const version = rootPkg.version;

const packages = [
  "packages/clients/taladb",
  "packages/bindings/web",
  "packages/bindings/node",
  "packages/bindings/react-native",
  "packages/clients/react",
];

// `--check <version>`: change nothing; fail unless every file this script
// writes already carries <version>.
// The release workflow runs this against the tag before anything is built,
// because publishing takes its versions from these files, not from the tag.
if (process.argv[2] === "--check") {
  const expected = process.argv[3] ?? version;
  const read = (path) => readFileSync(resolve(root, path), "utf8");
  const found = [["package.json", version]];
  for (const pkg of packages) {
    found.push([`${pkg}/package.json`, JSON.parse(read(`${pkg}/package.json`)).version]);
  }
  found.push(["Cargo.toml", /^version\s*=\s*"([^"]*)"/m.exec(read("Cargo.toml"))?.[1]]);
  found.push(["Cargo.lock (taladb)", /name = "taladb"\nversion = "([^"]*)"/.exec(read("Cargo.lock"))?.[1]]);
  // The docs nav badge reads the root package.json (`v${pkg.version}`) since
  // the docs redesign; an older config spells the version out.
  const vp = read("docs/.vitepress/config.mts");
  found.push(["docs/.vitepress/config.mts", /`v\$\{pkg\.version\}`/.test(vp) ? version : /text:\s*"v(\d+\.\d+\.\d+[^"]*)"/.exec(vp)?.[1]]);
  const problems = found
    .filter(([, actual]) => actual !== expected)
    .map(([path, actual]) => `${path} has ${actual ?? "no version"}`);
  if (problems.length) {
    console.error(`✗ not ready to release ${expected}:\n  ${problems.join("\n  ")}`);
    console.error("  Run `node scripts/sync-version.js` after setting package.json.");
    process.exit(1);
  }
  console.log(`✓ every manifest, Cargo.lock and the docs badge are at ${expected}`);
  process.exit(0);
}

for (const pkg of packages) {
  const pkgPath = resolve(root, pkg, "package.json");
  const pkgJson = JSON.parse(readFileSync(pkgPath, "utf8"));
  pkgJson.version = version;

  // Sync taladb / @taladb/* dependency references, but leave workspace:* untouched
  for (const depField of [
    "dependencies",
    "devDependencies",
    "peerDependencies",
    "optionalDependencies",
  ]) {
    if (!pkgJson[depField]) continue;
    for (const dep of Object.keys(pkgJson[depField])) {
      if (
        (dep === "taladb" || dep.startsWith("@taladb/")) &&
        pkgJson[depField][dep] !== "workspace:*"
      ) {
        pkgJson[depField][dep] = `^${version}`;
      }
    }
  }

  writeFileSync(pkgPath, JSON.stringify(pkgJson, null, 2) + "\n");
  console.log(`✓ ${pkg} → ${version}`);
}

// Sync Cargo.toml workspace version
const cargoPath = resolve(root, "Cargo.toml");
let cargo = readFileSync(cargoPath, "utf8");
cargo = cargo.replace(/^(version\s*=\s*)"[^"]*"/m, `$1"${version}"`);
writeFileSync(cargoPath, cargo);
console.log(`✓ Cargo.toml → ${version}`);

// Sync Cargo.lock — `cargo publish --locked` in the release workflow fails on
// a lockfile that still records the old workspace version. `-w` touches only
// the workspace's own crates, never third-party dependencies.
try {
  execFileSync("cargo", ["update", "-w"], { cwd: root, stdio: "inherit" });
  console.log(`✓ Cargo.lock → ${version}`);
} catch (err) {
  console.error(`✗ Cargo.lock not updated (${err.message}) — run \`cargo update -w\` before releasing`);
  process.exitCode = 1;
}

// Sync VitePress nav version badge
const vpConfigPath = resolve(root, "docs/.vitepress/config.mts");
let vpConfig = readFileSync(vpConfigPath, "utf8");
if (/`v\$\{pkg\.version\}`/.test(vpConfig)) {
  console.log("✓ docs/.vitepress/config.mts reads the version from package.json");
} else {
  vpConfig = vpConfig.replace(/(text:\s*"v)\d+\.\d+\.\d+(")/, `$1${version}$2`);
  writeFileSync(vpConfigPath, vpConfig);
  console.log(`✓ docs/.vitepress/config.mts → v${version}`);
}
