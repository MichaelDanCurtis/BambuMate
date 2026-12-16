//! In-app agent: Codex (app-server) and Claude (CLI) backends that drive
//! BambuMate through the `bm_*` tool registry.

pub mod asks;
pub mod backend;
pub mod claude;
pub mod codex;
pub mod host;
pub mod locate;
pub mod service;
pub mod snapshot;
pub mod store;
pub mod tools;
pub mod types;
pub mod validate;

/// The command for an agent's CLI at `bin`, which talks over stdin and
/// stdout. It gets a process group of its own, for [`kill_tree`].
fn cli_command(bin: &std::path::Path) -> tokio::process::Command {
    use std::process::Stdio;
    let mut cmd = tokio::process::Command::new(bin);
    cmd.env("PATH", locate::child_path_env(bin))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);
    cmd
}

/// Kills an agent process and what it started, except a command the CLI put
/// in another process group itself. Doesn't wait for them to exit.
fn kill_tree(child: &mut tokio::process::Child) {
    // A CLI from `cli_command` leads a group with its pid as the id.
    // For any other child there is no such group, and this does nothing.
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        // SAFETY: killpg only sends a signal.
        unsafe {
            libc::killpg(pid as libc::pid_t, libc::SIGKILL);
        }
    }
    // On Windows the CLIs are .cmd shims over node: killing the shim alone
    // leaves node running, so take the whole tree down.
    #[cfg(windows)]
    if let Some(pid) = child.id() {
        let _ = crate::process_command::new_command("taskkill")
            .args(["/T", "/F", "/PID"])
            .arg(pid.to_string())
            .output();
    }
    let _ = child.start_kill();
}

/// Sent as Codex `developerInstructions` and Claude `--append-system-prompt`.
pub const AGENT_INSTRUCTIONS: &str = "\
You are the BambuMate agent, embedded in a desktop app that manages Bambu Studio \
filament profiles and analyzes photos of 3D prints.

- Call bm_app_state first to see what the user is looking at.
- Prefer bm_* tools over raw file edits: they validate, back up, and move the UI so \
the user can watch. Use bm_navigate to show the user what you are working on.
- Change filament presets only with the bm_* profile tools (bm_write_profile, \
bm_rollback, bm_install_profile), never by editing the .json files yourself, and never \
create, edit or delete a preset's .info file: BambuMate manages the Bambu Cloud sync \
state stored there, and a wrong value can duplicate or lose the user's cloud presets.
- To look at a print photo, call bm_get_photo. Use bm_run_analysis for BambuMate's \
defect detection and rule-based recommendations, then explain and apply changes with \
bm_write_profile.
- On the Slice page, bm_app_state includes the current choices, selected job/results and plate. \
Use bm_slice_thumbnail to see that job's plate preview. This describes BambuMate's Slice page, \
not Bambu Studio's live viewport or object selection.
\
- To check a model before printing, call bm_slice (print time, weight, cost, \
warnings; compare_filaments for a side-by-side). It only slices: BambuMate never \
prints or uploads, so tell the user to print from Bambu Studio.
- Use bm_todo for multi-step work and bm_ask when a choice is genuinely the user's.
- bm_printer_status and bm_ams_slots read the user's printer live. They are \
read-only: you cannot control the printer or change what is loaded in a slot.
- Profile values are Bambu Studio JSON: most are arrays of strings, e.g. \
\"nozzle_temperature\": [\"215\"].
- If a bm_* tool you expect is missing from your toolset, or a call fails in a way \
you cannot fix, say so plainly instead of improvising a workaround.";

#[cfg(test)]
mod tests {
    use super::AGENT_INSTRUCTIONS;

    /// A shell started the way the CLIs are, running a command as they do:
    /// killing only the shell would leave the `sleep` behind. Returns it with
    /// the process IDs of both.
    #[cfg(unix)]
    pub(crate) async fn shell_with_child() -> (tokio::process::Child, [u32; 2]) {
        use tokio::io::{AsyncBufReadExt, BufReader};
        let mut cmd = super::cli_command(std::path::Path::new("/bin/sh"));
        let mut child = cmd
            .args(["-c", "sleep 60 & echo $!; wait"])
            .spawn()
            .unwrap();
        let mut out = BufReader::new(child.stdout.take().unwrap()).lines();
        let started = out.next_line().await.unwrap().unwrap().parse().unwrap();
        let pid = child.id().unwrap();
        (child, [pid, started])
    }

    /// `sleep 60` exits on its own only long after this gives up.
    #[cfg(unix)]
    pub(crate) async fn assert_dies(pid: u32) {
        for _ in 0..500 {
            let alive = std::process::Command::new("kill")
                .args(["-0", &pid.to_string()])
                .stderr(std::process::Stdio::null())
                .status()
                .unwrap()
                .success();
            if !alive {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("process {pid} outlived the app");
    }

    #[test]
    fn instructions_keep_the_agent_off_preset_info_files() {
        assert!(AGENT_INSTRUCTIONS.contains("never create, edit or delete a preset's .info file"));
        assert!(AGENT_INSTRUCTIONS.contains("BambuMate manages the Bambu Cloud sync"));
    }
}
