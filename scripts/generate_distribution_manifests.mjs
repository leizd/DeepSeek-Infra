#!/usr/bin/env node
/**
 * Generate or validate Homebrew, Scoop, and Winget distribution manifests
 * synchronized with root VERSION and optional SHA256SUMS.txt.
 *
 * Usage:
 *   node scripts/generate_distribution_manifests.mjs --check
 *   node scripts/generate_distribution_manifests.mjs --version 5.0.0 --checksums dist/SHA256SUMS.txt
 */

import { existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..");

function parseArgs(argv) {
  const args = { check: false, version: "", checksums: "" };
  for (let i = 0; i < argv.length; i++) {
    const token = argv[i];
    if (token === "--check") args.check = true;
    else if (token === "--version" && argv[i + 1]) args.version = argv[++i].trim();
    else if (token === "--checksums" && argv[i + 1]) args.checksums = argv[++i].trim();
  }
  return args;
}

function readChecksums(filePath) {
  const map = new Map();
  if (!filePath || !existsSync(filePath)) return map;
  for (const line of readFileSync(filePath, "utf8").split(/\r?\n/)) {
    const match = line.trim().match(/^([0-9a-fA-F]{64})\s+\*?(.+)$/);
    if (match) map.set(match[2].trim(), match[1].toLowerCase());
  }
  return map;
}

function getHash(checksums, filename, fallback) {
  return checksums.get(filename) ?? fallback;
}

function renderHomebrew(version, checksums) {
  const darwinArm = getHash(checksums, `deepseek-infra-${version}-darwin-arm64.tar.gz`, "PLACEHOLDER_DARWIN_ARM64_SHA256");
  const darwinAmd = getHash(checksums, `deepseek-infra-${version}-darwin-amd64.tar.gz`, "PLACEHOLDER_DARWIN_AMD64_SHA256");
  const linuxArm = getHash(checksums, `deepseek-infra-${version}-linux-arm64.tar.gz`, "PLACEHOLDER_LINUX_ARM64_SHA256");
  const linuxAmd = getHash(checksums, `deepseek-infra-${version}-linux-amd64.tar.gz`, "PLACEHOLDER_LINUX_AMD64_SHA256");
  return `class DeepseekInfra < Formula
  desc "Local-first zero-Python Rust + Go agentic AI runtime, Memory 2.0 graph & durable coding workbench"
  homepage "https://github.com/leizd/DeepSeek-Infra"
  version "${version}"
  license "MIT"

  on_macos do
    if Hardware::CPU.arm?
      url "https://github.com/leizd/DeepSeek-Infra/releases/download/v#{version}/deepseek-infra-#{version}-darwin-arm64.tar.gz"
      sha256 "${darwinArm}"
    else
      url "https://github.com/leizd/DeepSeek-Infra/releases/download/v#{version}/deepseek-infra-#{version}-darwin-amd64.tar.gz"
      sha256 "${darwinAmd}"
    end
  end

  on_linux do
    if Hardware::CPU.arm?
      url "https://github.com/leizd/DeepSeek-Infra/releases/download/v#{version}/deepseek-infra-#{version}-linux-arm64.tar.gz"
      sha256 "${linuxArm}"
    else
      url "https://github.com/leizd/DeepSeek-Infra/releases/download/v#{version}/deepseek-infra-#{version}-linux-amd64.tar.gz"
      sha256 "${linuxAmd}"
    end
  end

  def install
    libexec.install "bin/deepseek-launch",
                    "bin/deepseekd",
                    "bin/deepseek-gateway",
                    "bin/deepseek-worker",
                    "bin/deepseek-cli",
                    "bin/deepseek-federation-node"
    pkgshare.install "static", "skills"

    (bin/"deepseek-infra").write_env_script(
      libexec/"deepseek-launch",
      DEEPSEEK_INFRA_STATIC_DIR: "#{pkgshare}/static",
      DEEPSEEK_INFRA_BUNDLE_ROOT: pkgshare.to_s,
      DEEPSEEK_RUNTIME_MODE: "python_disabled",
      DEEPSEEKD_MODE: "authoritative",
    )
    bin.install_symlink libexec/"deepseek-cli" => "deepseek-cli"
  end

  service do
    run [opt_bin/"deepseek-infra", "--server"]
    keep_alive true
    working_dir var/"deepseek-infra"
    environment_variables DEEPSEEK_INFRA_ROOT: (var/"deepseek-infra").to_s,
                          GATEWAY_BIND_ADDR: "127.0.0.1:8000"
    log_path var/"log/deepseek-infra.log"
    error_log_path var/"log/deepseek-infra.err.log"
  end

  def caveats
    <<~EOS
      DeepSeek Infra #{version} runs natively in Rust + Go with zero Python runtime.
      Start the local workbench on http://127.0.0.1:8000:
        deepseek-infra --server
      Or run as a background service:
        brew services start deepseek-infra
      Use the single-binary durable coding agent CLI:
        deepseek-cli --help
    EOS
  end

  test do
    assert_predicate opt_bin/"deepseek-infra", :executable?
    assert_predicate opt_bin/"deepseek-cli", :executable?
    assert_predicate pkgshare/"static/ui/index.html", :exist?
  end
end
`;
}

function renderScoop(version, checksums) {
  const winHash = getHash(checksums, `deepseek-infra-${version}-windows-amd64.zip`, "PLACEHOLDER_WINDOWS_AMD64_SHA256");
  const payload = {
    version,
    description: "Local-first zero-Python Rust + Go agentic AI runtime, Memory 2.0 graph, and durable coding workbench",
    homepage: "https://github.com/leizd/DeepSeek-Infra",
    license: "MIT",
    architecture: {
      "64bit": {
        url: `https://github.com/leizd/DeepSeek-Infra/releases/download/v${version}/deepseek-infra-${version}-windows-amd64.zip`,
        hash: winHash,
      },
    },
    bin: [
      ["bin/deepseek-launch.exe", "deepseek-infra"],
      "bin/deepseek-cli.exe",
      "bin/deepseekd.exe",
      "bin/deepseek-gateway.exe",
      "bin/deepseek-worker.exe",
    ],
    env_set: {
      DEEPSEEK_RUNTIME_MODE: "python_disabled",
      DEEPSEEKD_MODE: "authoritative",
    },
    persist: ["data", ".env"],
    notes: [
      "Start the local workbench on http://127.0.0.1:8000 with: deepseek-infra --server",
      "Run the durable coding agent CLI with: deepseek-cli --help",
    ],
    checkver: { github: "https://github.com/leizd/DeepSeek-Infra" },
    autoupdate: {
      architecture: {
        "64bit": {
          url: "https://github.com/leizd/DeepSeek-Infra/releases/download/v$version/deepseek-infra-$version-windows-amd64.zip",
          hash: { url: "$baseurl/SHA256SUMS.txt" },
        },
      },
    },
  };
  return `${JSON.stringify(payload, null, 2)}\n`;
}

function renderWingetInstaller(version, checksums) {
  const winHash = getHash(checksums, `deepseek-infra-${version}-windows-amd64.zip`, "PLACEHOLDER_WINDOWS_AMD64_SHA256").toUpperCase();
  return `# yaml-language-server: $schema=https://aka.ms/winget-manifest.installer.1.6.0.schema.json
PackageIdentifier: leizd.DeepSeekInfra
PackageVersion: ${version}
InstallerType: zip
NestedInstallerType: portable
NestedInstallerFiles:
  - RelativeFilePath: bin\\deepseek-launch.exe
    PortableCommandAlias: deepseek-infra
  - RelativeFilePath: bin\\deepseek-cli.exe
    PortableCommandAlias: deepseek-cli
Installers:
  - Architecture: x64
    InstallerUrl: https://github.com/leizd/DeepSeek-Infra/releases/download/v${version}/deepseek-infra-${version}-windows-amd64.zip
    InstallerSha256: ${winHash}
ManifestType: installer
ManifestVersion: 1.6.0
`;
}

function main() {
  const args = parseArgs(process.argv.slice(2));
  const version = args.version || readFileSync(resolve(ROOT, "VERSION"), "utf8").trim();
  const checksums = readChecksums(args.checksums ? resolve(ROOT, args.checksums) : "");

  const homebrewPath = resolve(ROOT, "packaging/homebrew/deepseek-infra.rb");
  const scoopPath = resolve(ROOT, "packaging/scoop/deepseek-infra.json");
  const wingetDir = resolve(ROOT, `packaging/winget/manifests/l/leizd/DeepSeekInfra/${version}`);
  const wingetVersionPath = resolve(wingetDir, "leizd.DeepSeekInfra.yaml");
  const wingetInstallerPath = resolve(wingetDir, "leizd.DeepSeekInfra.installer.yaml");
  const wingetLocalePath = resolve(wingetDir, "leizd.DeepSeekInfra.locale.en-US.yaml");

  if (args.check) {
    const errors = [];
    for (const file of [homebrewPath, scoopPath, wingetVersionPath, wingetInstallerPath, wingetLocalePath]) {
      if (!existsSync(file)) errors.push(`Missing distribution manifest: ${file}`);
    }
    if (!errors.length) {
      const rb = readFileSync(homebrewPath, "utf8");
      if (!rb.includes(`version "${version}"`)) errors.push(`Homebrew formula version mismatch (expected ${version})`);
      const scoop = JSON.parse(readFileSync(scoopPath, "utf8"));
      if (scoop.version !== version) errors.push(`Scoop manifest version mismatch (expected ${version}, got ${scoop.version})`);
      for (const yamlPath of [wingetVersionPath, wingetInstallerPath, wingetLocalePath]) {
        const text = readFileSync(yamlPath, "utf8");
        if (!text.includes(`PackageVersion: ${version}`)) errors.push(`${yamlPath} version mismatch`);
      }
    }
    if (errors.length) {
      console.error("Distribution manifest check failed:\n" + errors.join("\n"));
      process.exit(1);
    }
    console.log(`Distribution manifests OK for v${version} (Homebrew, Scoop, Winget).`);
    return;
  }

  mkdirSync(dirname(homebrewPath), { recursive: true });
  mkdirSync(dirname(scoopPath), { recursive: true });
  mkdirSync(wingetDir, { recursive: true });

  writeFileSync(homebrewPath, renderHomebrew(version, checksums), "utf8");
  writeFileSync(scoopPath, renderScoop(version, checksums), "utf8");
  writeFileSync(wingetInstallerPath, renderWingetInstaller(version, checksums), "utf8");
  console.log(`Generated Homebrew, Scoop, and Winget manifests for v${version}.`);
}

main();
