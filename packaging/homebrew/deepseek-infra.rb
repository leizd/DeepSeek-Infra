class DeepseekInfra < Formula
  desc "Local-first zero-Python Rust + Go agentic AI runtime, Memory 2.0 graph & durable coding workbench"
  homepage "https://github.com/leizd/DeepSeek-Infra"
  version "5.0.0"
  license "MIT"

  on_macos do
    if Hardware::CPU.arm?
      url "https://github.com/leizd/DeepSeek-Infra/releases/download/v#{version}/deepseek-infra-#{version}-darwin-arm64.tar.gz"
      sha256 "PLACEHOLDER_DARWIN_ARM64_SHA256"
    else
      url "https://github.com/leizd/DeepSeek-Infra/releases/download/v#{version}/deepseek-infra-#{version}-darwin-amd64.tar.gz"
      sha256 "PLACEHOLDER_DARWIN_AMD64_SHA256"
    end
  end

  on_linux do
    if Hardware::CPU.arm?
      url "https://github.com/leizd/DeepSeek-Infra/releases/download/v#{version}/deepseek-infra-#{version}-linux-arm64.tar.gz"
      sha256 "PLACEHOLDER_LINUX_ARM64_SHA256"
    else
      url "https://github.com/leizd/DeepSeek-Infra/releases/download/v#{version}/deepseek-infra-#{version}-linux-amd64.tar.gz"
      sha256 "PLACEHOLDER_LINUX_AMD64_SHA256"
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
