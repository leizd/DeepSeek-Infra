//! macOS Seatbelt (`sandbox-exec`) backend and cross-platform SBPL profile generator.
//!
//! Profile generation is compiled on all platforms so Linux/Windows CI can verify the
//! exact SBPL rules without requiring a macOS runner.

use std::path::Path;

use deepseek_policy::sandbox_policy::{SandboxNetworkMode, ValidatedSandboxSpec};

fn escape_sbpl(path: &Path) -> String {
    path.to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
}

/// Generates a deterministic Seatbelt (SBPL) profile confining writes strictly to
/// the canonical workspace and per-run temporary directory, denying host secrets and
/// blocking network access when `network_mode == None`.
pub fn render_seatbelt_profile(spec: &ValidatedSandboxSpec, run_tmp: &Path) -> String {
    let ws = escape_sbpl(&spec.canonical_workspace);
    let tmp = escape_sbpl(run_tmp);
    let mut lines = vec![
        "(version 1)".to_string(),
        "(deny default)".to_string(),
        "(allow process-exec)".to_string(),
        "(allow process-fork)".to_string(),
        "(allow signal (target self))".to_string(),
        "(allow sysctl-read)".to_string(),
        "(allow file-read* (subpath \"/usr\") (subpath \"/bin\") (subpath \"/sbin\") (subpath \"/System\") (subpath \"/Library\") (subpath \"/private/var/select\") (literal \"/dev/null\") (literal \"/dev/zero\") (literal \"/dev/urandom\"))".to_string(),
        format!("(allow file-read* file-write* (subpath \"{ws}\") (subpath \"{tmp}\"))"),
    ];
    for ro in &spec.read_only_paths {
        lines.push(format!(
            "(allow file-read* (subpath \"{}\"))",
            escape_sbpl(ro)
        ));
    }
    // Explicitly deny sensitive credential directories even if nested or symlinked.
    lines.push("(deny file-read* file-write* (regex #\"/\\.ssh(/|$)\" #\"/\\.aws(/|$)\" #\"/\\.gnupg(/|$)\" #\"/\\.env($|\\.)\"))".to_string());
    match spec.network_mode {
        SandboxNetworkMode::None => {
            lines.push("(deny network*)".to_string());
        }
        SandboxNetworkMode::Restricted => {
            lines.push("(deny network-inbound)".to_string());
            lines.push("(allow network-outbound (remote ip \"*:*\"))".to_string());
        }
        SandboxNetworkMode::Full => {
            lines.push("(allow network*)".to_string());
        }
    }
    lines.join("\n") + "\n"
}

#[cfg(target_os = "macos")]
pub mod runtime {
    use std::collections::BTreeMap;
    use std::os::unix::process::CommandExt;
    use std::path::Path;

    use deepseek_policy::sandbox_policy::{
        SandboxBackendCapability, SandboxBackendKind, ValidatedSandboxSpec,
    };
    use tokio::process::Command;

    unsafe extern "C" {
        fn setsid() -> i32;
        fn kill(pid: i32, sig: i32) -> i32;
    }

    pub fn probe_macos_capabilities() -> Vec<SandboxBackendCapability> {
        let available = Path::new("/usr/bin/sandbox-exec").is_file();
        vec![SandboxBackendCapability {
            kind: SandboxBackendKind::MacosSeatbelt,
            available,
            filesystem_isolated: available,
            network_isolated: available,
            process_tree_isolated: true,
            detail: if available {
                "/usr/bin/sandbox-exec available".to_string()
            } else {
                "/usr/bin/sandbox-exec not found".to_string()
            },
        }]
    }

    pub fn build_seatbelt_command(
        profile_path: &Path,
        program: &str,
        args: &[String],
        spec: &ValidatedSandboxSpec,
        env_map: &BTreeMap<String, String>,
        run_tmp: &Path,
    ) -> Command {
        let mut cmd = Command::new("/usr/bin/sandbox-exec");
        cmd.arg("-f")
            .arg(profile_path)
            .arg(program)
            .args(args)
            .current_dir(&spec.canonical_working_dir)
            .env_clear()
            .envs(env_map)
            .env("TMPDIR", run_tmp)
            .env("HOME", &spec.canonical_workspace);
        // SAFETY: setsid puts the sandboxed child in its own session/process group.
        unsafe {
            cmd.pre_exec(|| {
                let _ = setsid();
                Ok(())
            });
        }
        cmd
    }

    pub fn kill_process_tree(pid: u32) {
        if pid > 0 && pid <= i32::MAX as u32 {
            // SAFETY: SIGKILL to negative PGID cleans up all sandbox child descendants.
            unsafe {
                let _ = kill(-(pid as i32), 9);
                let _ = kill(pid as i32, 9);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use deepseek_policy::sandbox_policy::{SandboxSpec, validate_sandbox_spec};

    #[test]
    fn renders_strict_sbpl_profile_denying_network_and_secrets() {
        let ws = tempfile::tempdir().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let spec = SandboxSpec::for_workspace(ws.path().to_path_buf());
        let validated = validate_sandbox_spec(&spec, "").unwrap();
        let sbpl = render_seatbelt_profile(&validated, tmp.path());
        assert!(sbpl.contains("(deny default)"));
        assert!(sbpl.contains("(deny network*)"));
        assert!(sbpl.contains("\\.ssh"));
        assert!(sbpl.contains("\\.env"));
        assert!(sbpl.contains(&escape_sbpl(&validated.canonical_workspace)));
    }
}
