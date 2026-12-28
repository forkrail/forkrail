//! What goes into a backup, and comes back from one, by way of this helper: from or to a locked program
//! run as the user whose files they are, in frames on the connection of who asked.

use std::io::{Read, Write};
use std::process::{Child, Command, Stdio};

use forkrail_common::boxes::MAX_FRAME;

use crate::run::command;

/// `systemd-run`, for a program that reads or fills what `properties` give it, as `user`, and has
/// nothing else to write to but a `/tmp`. The program's name and arguments come after.
pub fn locked(unit: &str, user: &str, properties: &[String]) -> Command {
    const LOCKS: [&str; 32] = [
        "NoNewPrivileges=yes",
        "CapabilityBoundingSet=",
        "UMask=0077",
        "PrivateTmp=yes",
        "PrivateDevices=yes",
        "PrivateIPC=yes",
        "PrivateNetwork=yes",
        "ProtectSystem=strict",
        "ProtectHome=yes",
        "ProtectProc=invisible",
        "ProtectClock=yes",
        "ProtectHostname=yes",
        "ProtectControlGroups=yes",
        "ProtectKernelLogs=yes",
        "ProtectKernelModules=yes",
        "ProtectKernelTunables=yes",
        "RemoveIPC=yes",
        "RestrictNamespaces=yes",
        "RestrictRealtime=yes",
        "RestrictSUIDSGID=yes",
        "RestrictAddressFamilies=AF_UNIX",
        "LockPersonality=yes",
        "MemoryDenyWriteExecute=yes",
        "SystemCallArchitectures=native",
        "SystemCallFilter=@system-service",
        "SystemCallFilter=~@privileged @resources",
        "SystemCallErrorNumber=EPERM",
        "LimitCORE=0",
        "MemoryMax=256M",
        "TasksMax=16",
        "Nice=19",
        "IOSchedulingClass=idle",
    ];
    let mut command = command("systemd-run");
    command.args(["--quiet", "--pipe", "--wait", "--collect", "--slice=forkrail-builds.slice"]);
    command.args([format!("--unit={unit}.service"), format!("--property=User={user}")]);
    command.args(LOCKS.iter().map(|p| format!("--property={p}")));
    command.args(properties.iter().map(|p| format!("--property={p}")));
    command.arg("--");
    command
}

/// What `program` writes to `out`, in frames. The last frame is there also when it's not all, or when
/// there's no program: the answer after it says so.
pub fn send(program: Result<Command, String>, out: &mut impl Write) -> Result<(), String> {
    let sent = program.and_then(|program| send_all(program, out));
    let ended = out.write_all(&0u32.to_be_bytes()).map_err(|e| e.to_string());
    sent.and(ended)
}

fn send_all(mut program: Command, out: &mut impl Write) -> Result<(), String> {
    let mut child = program.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| format!("systemd-run: {e}"))?;
    let mut from = child.stdout.take().expect("a pipe");
    let copied = (|| -> std::io::Result<()> {
        let mut frame = vec![0; MAX_FRAME];
        loop {
            let read = from.read(&mut frame)?;
            if read == 0 {
                return Ok(());
            }
            out.write_all(&(read as u32).to_be_bytes())?;
            out.write_all(&frame[..read])?;
        }
    })();
    // Without its other end it stops, if it hasn't.
    drop(from);
    said(child)?;
    copied.map_err(|e| e.to_string())
}

/// Give `program` what comes in frames `from` whoever restores it.
pub fn fill(program: Result<Command, String>, from: &mut impl Read) -> Result<(), String> {
    let started = program.and_then(|mut program| program.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn().map_err(|e| format!("systemd-run: {e}")));
    let mut child = match started {
        Ok(child) => child,
        Err(e) => return frames(from, &mut std::io::sink()).and(Err(e)),
    };
    let mut to = child.stdin.take().expect("a pipe");
    let copied = frames(from, &mut to);
    drop(to);
    // What it says of it is why, if it's the one that stopped.
    said(child)?;
    copied
}

/// Copy frames up to their end. To the end also when `to` takes no more: whoever sends them only
/// then hears why.
fn frames(from: &mut impl Read, to: &mut impl Write) -> Result<(), String> {
    let (mut size, mut frame, mut failed) = ([0; 4], vec![0; MAX_FRAME], None);
    loop {
        from.read_exact(&mut size).map_err(|e| format!("what was sent was cut short: {e}"))?;
        let size = u32::from_be_bytes(size) as usize;
        if size == 0 {
            return failed.map_or(Ok(()), Err);
        }
        let frame = frame.get_mut(..size).ok_or("a frame longer than one can be")?;
        from.read_exact(frame).map_err(|e| format!("what was sent was cut short: {e}"))?;
        if failed.is_none() {
            failed = to.write_all(frame).err().map(|e| e.to_string());
        }
    }
}

/// Wait for its end: why it failed, by its own words.
fn said(child: Child) -> Result<(), String> {
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    let said = String::from_utf8_lossy(&out.stderr);
    let said: String = said.trim().chars().take(500).collect();
    match out.status.success() {
        true if said.is_empty() => Ok(()),
        // Something it could do, though not as it wished.
        true => {
            eprintln!("forkrail-helper: a backup: {said}");
            Ok(())
        }
        false => Err(if said.is_empty() { format!("the program for it ended with {}", out.status) } else { said }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_end_where_they_say() {
        let framed = |parts: &[&[u8]]| parts.iter().flat_map(|p| [&(p.len() as u32).to_be_bytes()[..], p].concat()).collect::<Vec<u8>>();
        let mut out = Vec::new();
        frames(&mut &framed(&[b"one ", b"two", b""])[..], &mut out).unwrap();
        assert_eq!(out, b"one two");
        assert!(frames(&mut &framed(&[b"one"])[..], &mut Vec::new()).is_err(), "no end");
        assert!(frames(&mut &[0, 0, 0, 9, 1][..], &mut Vec::new()).is_err(), "cut in a frame");
        assert!(frames(&mut &(MAX_FRAME as u32 + 1).to_be_bytes()[..], &mut Vec::new()).is_err(), "too long");
        // One that takes nothing: read to the end all the same.
        let all = framed(&[b"one", b"two", b""]);
        let mut from = &all[..];
        assert!(frames(&mut from, &mut &mut [0u8; 0][..]).is_err() && from.is_empty());
    }
}
