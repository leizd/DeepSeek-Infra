import { execFileSync } from "node:child_process";
import { copyFile, lstat, mkdir, mkdtemp, readFile, realpath, rename, rm, writeFile } from "node:fs/promises";
import path from "node:path";

import { catalog, downloadModels, downloadVerified, hashFile } from "./provision_local_ai_models.mjs";

const ABIS = ["arm64-v8a", "x86_64"];
const NDK_REVISION = "27.3.13750724";

function run(command, args) {
  execFileSync(command, args, { stdio: "inherit" });
}

async function buildServer(source, ndk, work, abi, destination) {
  const build = path.join(work, abi);
  run("cmake", [
    "-S", source, "-B", build, "-G", "Ninja",
    `-DCMAKE_TOOLCHAIN_FILE=${path.join(ndk, "build", "cmake", "android.toolchain.cmake")}`,
    `-DANDROID_ABI=${abi}`,
    "-DANDROID_PLATFORM=android-24",
    "-DANDROID_STL=c++_static",
    "-DANDROID_SUPPORT_FLEXIBLE_PAGE_SIZES=ON",
    "-DCMAKE_EXE_LINKER_FLAGS=-Wl,-z,max-page-size=16384 -Wl,-z,common-page-size=16384",
    "-DCMAKE_BUILD_TYPE=Release",
    "-DBUILD_SHARED_LIBS=OFF",
    "-DGGML_BACKEND_DL=OFF",
    "-DGGML_NATIVE=OFF",
    "-DGGML_LLAMAFILE=OFF",
    "-DGGML_CPU_ALL_VARIANTS=OFF",
    "-DGGML_AVX=OFF",
    "-DGGML_AVX2=OFF",
    "-DGGML_FMA=OFF",
    "-DGGML_F16C=OFF",
    "-DGGML_OPENMP=OFF",
    "-DGGML_CPU_KLEIDIAI=OFF",
    "-DLLAMA_BUILD_TOOLS=ON",
    "-DLLAMA_BUILD_SERVER=ON",
    "-DLLAMA_BUILD_TESTS=OFF",
    "-DLLAMA_BUILD_EXAMPLES=OFF",
    "-DLLAMA_CURL=OFF",
    "-DLLAMA_OPENSSL=OFF",
  ]);
  run("cmake", ["--build", build, "--target", "llama-server", "--parallel", "4"]);
  await mkdir(path.dirname(destination), { recursive: true });
  await copyFile(path.join(build, "bin", "llama-server"), destination);
  return hashFile(destination);
}

async function prepare(ndk, destination) {
  const ndkProperties = await readFile(path.join(ndk, "source.properties"), "utf8");
  if (!ndkProperties.split(/\r?\n/u).includes(`Pkg.Revision = ${NDK_REVISION}`)) {
    throw new Error(`Expected Android NDK ${NDK_REVISION}`);
  }
  const parent = await realpath(path.dirname(path.resolve(destination)));
  const target = path.join(parent, path.basename(destination));
  const exists = await lstat(target).then(() => true, (error) => {
    if (error.code === "ENOENT") return false;
    throw error;
  });
  if (exists) throw new Error(`An Android model pack already exists at ${target}`);

  const work = await mkdtemp(path.join(parent, ".deepseek-android-ai-"));
  try {
    const source = path.join(work, "llama.cpp");
    const pack = path.join(work, "pack");
    const models = path.join(pack, "models");
    await mkdir(models, { recursive: true });
    run("git", ["init", "--quiet", source]);
    const revision = catalog.llamaCpp.revision;
    run("git", ["-C", source, "fetch", "--depth=1", "https://github.com/ggml-org/llama.cpp.git", revision]);
    const fetched = execFileSync("git", ["-C", source, "rev-parse", "FETCH_HEAD"], { encoding: "utf8" }).trim();
    if (fetched !== revision) throw new Error("Unexpected llama.cpp source revision");
    run("git", ["-C", source, "checkout", "--quiet", "--detach", fetched]);

    const servers = {};
    for (const abi of ABIS) {
      servers[abi] = await buildServer(source, ndk, work, abi, path.join(pack, "bin", abi, "llama-server"));
    }
    const profiles = await downloadModels(models);
    for (const [abi, serverSha256] of Object.entries(servers)) {
      const profile = { schemaVersion: 1, serverSha256, ...profiles };
      await writeFile(path.join(models, `local-inference-${abi}.json`), JSON.stringify(profile, null, 2) + "\n");
    }
    for (const [filename, license] of Object.entries(catalog.licenses)) {
      await downloadVerified(license, path.join(models, filename));
    }
    await writeFile(path.join(models, "provenance.json"), JSON.stringify({
      ndk: NDK_REVISION,
      llamaCppRevision: fetched,
      binaries: servers,
      models: catalog.models,
    }, null, 2) + "\n");
    await rename(pack, target);
    console.log(`Prepared Android model pack at ${target}`);
  } finally {
    await rm(work, { recursive: true, force: true });
  }
}

try {
  if (process.argv.length !== 4) {
    throw new Error("Usage: node scripts/provision_android_local_ai.mjs <ndk-directory> <new-model-pack-directory>");
  }
  await prepare(await realpath(process.argv[2]), process.argv[3]);
} catch (error) {
  console.error(error instanceof Error ? error.message : String(error));
  process.exitCode = 1;
}
