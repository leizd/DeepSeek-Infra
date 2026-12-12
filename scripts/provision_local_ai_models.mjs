import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { createReadStream, createWriteStream } from "node:fs";
import { lstat, mkdir, mkdtemp, readFile, readdir, realpath, rename, rm, stat, writeFile } from "node:fs/promises";
import path from "node:path";
import { Transform } from "node:stream";
import { pipeline } from "node:stream/promises";
import { pathToFileURL } from "node:url";

export const catalog = JSON.parse(await readFile(new URL("../release/local_ai_model_pack_v1.json", import.meta.url), "utf8"));
const downloadHosts = [
  "github.com",
  "githubusercontent.com",
  "huggingface.co",
  "hf.co",
  "apache.org",
];

async function openDownload(url) {
  const timeout = AbortSignal.timeout(15 * 60_000);
  for (let redirects = 0; redirects < 6; redirects++) {
    const parsed = new URL(url);
    const allowed = downloadHosts.some((host) =>
      parsed.hostname === host || parsed.hostname.endsWith(`.${host}`));
    if (parsed.protocol !== "https:" || !allowed || parsed.username || parsed.password || parsed.port) {
      throw new Error("Unexpected download origin for the pinned model pack");
    }
    const response = await fetch(parsed, { redirect: "manual", signal: timeout });
    if ([301, 302, 303, 307, 308].includes(response.status)) {
      const destination = response.headers.get("location");
      await response.body?.cancel();
      if (!destination) throw new Error("A model pack download returned an empty redirect");
      url = new URL(destination, parsed);
      continue;
    }
    if (!response.ok || !response.body) {
      await response.body?.cancel();
      throw new Error(`Model pack source returned HTTP ${response.status}`);
    }
    return response.body;
  }
  throw new Error("Too many model pack download redirects");
}

export async function downloadVerified(asset, file) {
  const hash = createHash("sha256");
  let received = 0;
  const verify = new Transform({
    transform(chunk, _encoding, callback) {
      received += chunk.length;
      if (received > asset.bytes) {
        callback(new Error("Download exceeds its pinned size"));
        return;
      }
      hash.update(chunk);
      callback(null, chunk);
    },
  });
  await pipeline(await openDownload(asset.url), verify, createWriteStream(file, { flags: "wx" }));
  if (received !== asset.bytes || hash.digest("hex") !== asset.sha256) {
    throw new Error(`Size or SHA-256 mismatch for ${path.basename(file)}`);
  }
}

export async function hashFile(file) {
  const hash = createHash("sha256");
  for await (const chunk of createReadStream(file)) hash.update(chunk);
  return hash.digest("hex");
}

export async function downloadModels(directory) {
  const profiles = {};
  for (const [role, model] of Object.entries(catalog.models)) {
    console.log(`Downloading ${model.file}`);
    await downloadVerified(model, path.join(directory, model.file));
    const { file, sha256, alias, contextTokens, dimensions } = model;
    profiles[role] = { file, sha256, alias, contextTokens, dimensions };
  }
  return profiles;
}

async function findServer(dir, filename) {
  for (const entry of await readdir(dir, { withFileTypes: true })) {
    const candidate = path.join(dir, entry.name);
    if (entry.isFile() && entry.name === filename) return candidate;
    if (entry.isDirectory()) {
      const nested = await findServer(candidate, filename);
      if (nested) return nested;
    }
  }
  return null;
}

async function install(bundleRoot) {
  const target = `${process.platform}-${process.arch}`;
  const asset = catalog.llamaCpp.runtimes[target];
  if (catalog.schemaVersion !== 1 || !asset) throw new Error(`Unsupported model pack target ${target}`);
  const destination = path.join(bundleRoot, "local-ai");
  const exists = await lstat(destination).then(() => true, (err) => {
    if (err.code === "ENOENT") return false;
    throw err;
  });
  if (exists) throw new Error(`A model pack already exists at ${destination}`);

  const temporary = await mkdtemp(path.join(bundleRoot, ".local-ai-"));
  try {
    const pack = path.join(temporary, "pack");
    const extract = path.join(temporary, "extract");
    const archive = path.join(temporary, path.posix.basename(new URL(asset.url).pathname));
    await mkdir(pack);
    await mkdir(extract);
    console.log(`Downloading verified llama.cpp runtime for ${target}`);
    await downloadVerified(asset, archive);

    const entries = execFileSync("tar", ["-tf", archive], { encoding: "utf8" }).trim().split(/\r?\n/u);
    if (entries.some((entry) => {
      const name = entry.replaceAll("\\", "/");
      return path.posix.isAbsolute(name) || /^[A-Za-z]:/u.test(name) || name.split("/").includes("..");
    })) {
      throw new Error("Unexpected path in the pinned llama.cpp archive");
    }
    execFileSync("tar", ["-xf", archive, "-C", extract], { stdio: "inherit" });
    const filename = process.platform === "win32" ? "llama-server.exe" : "llama-server";
    const server = await findServer(extract, filename);
    if (!server) throw new Error("The pinned llama.cpp archive is missing llama-server");
    const serverSha256 = await hashFile(server);
    await rename(path.dirname(server), path.join(pack, "bin"));
    const manifest = { schemaVersion: 1, serverSha256, ...await downloadModels(pack) };
    const licenseDir = path.join(pack, "licenses");
    await mkdir(licenseDir);
    for (const [filename, license] of Object.entries(catalog.licenses)) {
      await downloadVerified(license, path.join(licenseDir, filename));
    }
    await writeFile(path.join(pack, "provenance.json"), JSON.stringify({
      target,
      runtime: { release: catalog.llamaCpp.release, revision: catalog.llamaCpp.revision, ...asset },
      models: catalog.models,
    }, null, 2) + "\n");
    await writeFile(path.join(pack, "local-inference.json"), JSON.stringify(manifest, null, 2) + "\n");
    await rename(pack, destination);
    console.log(`Installed offline model pack at ${destination}`);
  } finally {
    await rm(temporary, { recursive: true, force: true });
  }
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  try {
    if (process.argv.length !== 3) throw new Error("Usage: node scripts/provision_local_ai_models.mjs <native-bundle-root>");
    const bundleRoot = await realpath(process.argv[2]);
    if (!(await stat(bundleRoot)).isDirectory()) throw new Error("Expected a native bundle directory");
    await install(bundleRoot);
  } catch (error) {
    console.error(error instanceof Error ? error.message : String(error));
    process.exitCode = 1;
  }
}
