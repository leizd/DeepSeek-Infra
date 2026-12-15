//! Optional hardened Container (`docker`/`podman`) and MicroVM (`firecracker`/`cloud-hypervisor`)
//! sandbox backends.
//!
//! Security defaults (ADR-0051 / Threat Model):
//! - Non-root UID/GID (`10001:10001`), `--cap-drop=ALL`, `--security-opt=no-new-privileges:true`
//! - Read-only rootfs (`--read-only`) + bounded `noexec,nosuid` `/tmp` tmpfs
//! - Single workspace bind mount at `/workspace` (no Docker socket, no host PID namespace)
//! - `--network=none` by default, `--pids-limit`, `--memory`, `--cpus`, `--init`, `--rm`
//! - Unavailable runtime fails closed with explicit diagnostics; never downgrades to local.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use deepseek_policy::sandbox_policy::{
    SandboxBackendCapability, SandboxBackendKind, SandboxNetworkMode, ValidatedSandboxSpec,
};
use tokio::process::Command;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerRuntimeInfo {
    pub binary: PathBuf,
    pub kind: &'static str,
}

fn find_in_path(binary_name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(binary_name);
        if candidate.is_file() {
            return Some(candidate);
        }
        #[cfg(windows)]
        {
            let exe = dir.join(format!("{binary_name}.exe"));
            if exe.is_file() {
                return Some(exe);
            }
        }
    }
    None
}

pub fn detect_container_runtime() -> Option<ContainerRuntimeInfo> {
    if let Some(binary) = find_in_path("docker") {
        return Some(ContainerRuntimeInfo {
            binary,
            kind: "docker",
        });
    }
    if let Some(binary) = find_in_path("podman") {
        return Some(ContainerRuntimeInfo {
            binary,
            kind: "podman",
        });
    }
    None
}

pub fn probe_container_and_microvm_capabilities() -> Vec<SandboxBackendCapability> {
    let container_cap = match detect_container_runtime() {
        Some(rt) => {
            // Verify daemon responsiveness synchronously with a fast check.
            let healthy = std::process::Command::new(&rt.binary)
                .arg("info")
                .arg("--format")
                .arg("{{.ServerVersion}}")
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .map(|status| status.success())
                .unwrap_or(false);
            SandboxBackendCapability {
                kind: SandboxBackendKind::Container,
                available: healthy,
                filesystem_isolated: true,
                network_isolated: true,
                process_tree_isolated: true,
                detail: if healthy {
                    format!("{} daemon responsive at {}", rt.kind, rt.binary.display())
                } else {
                    format!(
                        "{} binary found at {} but daemon is unreachable",
                        rt.kind,
                        rt.binary.display()
                    )
                },
            }
        }
        None => SandboxBackendCapability {
            kind: SandboxBackendKind::Container,
            available: false,
            filesystem_isolated: true,
            network_isolated: true,
            process_tree_isolated: true,
            detail: "neither docker nor podman binary found in PATH".to_string(),
        },
    };

    let kvm_present = cfg!(target_os = "linux") && Path::new("/dev/kvm").exists();
    let vmm_bin = find_in_path("firecracker").or_else(|| find_in_path("cloud-hypervisor"));
    let microvm_available = kvm_present && vmm_bin.is_some();
    let microvm_detail = match (kvm_present, vmm_bin) {
        (true, Some(bin)) => format!("KVM + VMM available at {}", bin.display()),
        (false, Some(bin)) => format!("VMM at {} found but /dev/kvm is unavailable", bin.display()),
        (true, None) => {
            "/dev/kvm present but neither firecracker nor cloud-hypervisor installed".to_string()
        }
        (false, None) => {
            "MicroVM requires Linux /dev/kvm and firecracker/cloud-hypervisor".to_string()
        }
    };
    let microvm_cap = SandboxBackendCapability {
        kind: SandboxBackendKind::MicroVm,
        available: microvm_available,
        filesystem_isolated: true,
        network_isolated: true,
        process_tree_isolated: true,
        detail: microvm_detail,
    };

    vec![container_cap, microvm_cap]
}

/// Renders the exact hardened `docker`/`podman run` argument vector.
pub fn build_container_args(
    container_name: &str,
    program: &str,
    args: &[String],
    spec: &ValidatedSandboxSpec,
    env_map: &BTreeMap<String, String>,
) -> Vec<String> {
    let mut argv = vec![
        "run".to_string(),
        "--rm".to_string(),
        "--init".to_string(),
        "--name".to_string(),
        container_name.to_string(),
        "--user".to_string(),
        "10001:10001".to_string(),
        "--read-only".to_string(),
        "--tmpfs".to_string(),
        "/tmp:rw,noexec,nosuid,size=128m".to_string(),
        "--cap-drop=ALL".to_string(),
        "--security-opt=no-new-privileges:true".to_string(),
        "--pids-limit".to_string(),
        spec.pids_limit.to_string(),
        "--memory".to_string(),
        spec.memory_bytes.to_string(),
        "--cpus".to_string(),
        format!("{:.3}", f64::from(spec.cpu_millis) / 1000.0),
    ];

    match spec.network_mode {
        SandboxNetworkMode::None => {
            argv.push("--network=none".to_string());
        }
        SandboxNetworkMode::Restricted => {
            argv.push("--network=none".to_string());
        }
        SandboxNetworkMode::Full => {}
    }

    let ws_mount = format!("{}:/workspace:rw", spec.canonical_workspace.display());
    argv.push("-v".to_string());
    argv.push(ws_mount);

    for (idx, ro) in spec.read_only_paths.iter().enumerate() {
        argv.push("-v".to_string());
        argv.push(format!("{}:/ro/{idx}:ro", ro.display()));
    }

    let rel = spec
        .canonical_working_dir
        .strip_prefix(&spec.canonical_workspace)
        .unwrap_or(Path::new(""));
    let container_cwd = if rel.as_os_str().is_empty() {
        "/workspace".to_string()
    } else {
        format!("/workspace/{}", rel.to_string_lossy().replace('\\', "/"))
    };
    argv.push("-w".to_string());
    argv.push(container_cwd);

    for (key, value) in env_map {
        argv.push("-e".to_string());
        argv.push(format!("{key}={value}"));
    }
    argv.push("-e".to_string());
    argv.push("HOME=/workspace".to_string());
    argv.push("-e".to_string());
    argv.push("TMPDIR=/tmp".to_string());

    argv.push(spec.container_image.clone());
    argv.push(program.to_string());
    argv.extend(args.iter().cloned());
    argv
}

pub fn build_container_command(
    runtime: &ContainerRuntimeInfo,
    container_name: &str,
    program: &str,
    args: &[String],
    spec: &ValidatedSandboxSpec,
    env_map: &BTreeMap<String, String>,
) -> Command {
    let mut cmd = Command::new(&runtime.binary);
    cmd.args(build_container_args(
        container_name,
        program,
        args,
        spec,
        env_map,
    ));
    cmd
}

/// Force-removes a sandbox container by name (idempotent; ignores already-removed containers).
pub async fn force_remove_container(runtime: &ContainerRuntimeInfo, container_name: &str) {
    let _ = Command::new(&runtime.binary)
        .arg("rm")
        .arg("-f")
        .arg(container_name)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use deepseek_policy::sandbox_policy::{SandboxSpec, validate_sandbox_spec};

    #[test]
    fn container_argv_enforces_hardened_non_root_flags() {
        let ws = tempfile::tempdir().unwrap();
        let spec = SandboxSpec::for_workspace(ws.path().to_path_buf());
        let validated = validate_sandbox_spec(&spec, "").unwrap();
        let env = BTreeMap::from([("LANG".to_string(), "C.UTF-8".to_string())]);
        let argv = build_container_args(
            "deepseek-sbx-test1",
            "echo",
            &["hello".to_string()],
            &validated,
            &env,
        );
        assert!(argv.contains(&"--user".to_string()));
        assert!(argv.contains(&"10001:10001".to_string()));
        assert!(argv.contains(&"--read-only".to_string()));
        assert!(argv.contains(&"--cap-drop=ALL".to_string()));
        assert!(argv.contains(&"--security-opt=no-new-privileges:true".to_string()));
        assert!(argv.contains(&"--network=none".to_string()));
        assert!(argv.contains(&"--init".to_string()));
        assert!(!argv.contains(&"--privileged".to_string()));
        assert!(!argv.iter().any(|arg| arg.contains("docker.sock")));
    }
}
