//! Running the few programs the helper uses, by argument list and never through a shell.

use std::io::Write;
use std::process::{Command, Stdio};

/// `program` with nothing of this process's environment.
pub fn command(program: &str) -> Command {
    let mut command = Command::new(program);
    command.env_clear().env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin").env("LC_ALL", "C");
    command
}

/// Run `program`, giving it `input`; its last words are the error.
pub fn run(program: &str, args: &[&str], input: &str) -> Result<String, String> {
    let mut child = command(program)
        .args(args)
        .stdin(if input.is_empty() { Stdio::null() } else { Stdio::piped() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("{program}: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        // One that ends early says why on stderr.
        let _ = stdin.write_all(input.as_bytes());
    }
    let out = child.wait_with_output().map_err(|e| format!("{program}: {e}"))?;
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
    }
    let said = String::from_utf8_lossy(&out.stderr);
    let said = said.trim();
    Err(format!("{program}: {}", if said.is_empty() { out.status.to_string() } else { said.chars().take(500).collect() }))
}
