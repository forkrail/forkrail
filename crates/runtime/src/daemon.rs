//! A program that runs beside its deployment's app for as long as that's production
//! (`forkrail_common::daemons`), in a box of its own on a server. The box's one invocation is the
//! program's life: it starts once the tunnel is up, so what it needs of the router is there (the
//! queues, purges), its output is the deployment's log as an app's is, and when it ends the
//! invocation does. The router makes a new box to start it again.

use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::sync::Arc;
use std::time::Duration;

use forkrail_common::daemons::{FOLDER, RUN_ENV, Run};
use tokio::process::Command;
use tokio::sync::watch;
use tracing::info;

use crate::{app, logs, mem};

/// Where a deployment's package is.
const PACKAGE: &str = "/var/task";
/// How long its last output may take to be read once it has ended, for what it started itself may
/// still hold the other end.
const LAST_WORDS: Duration = Duration::from_secs(1);

/// The program this box is for, if it's for one.
pub fn asked() -> Option<Run> {
    serde_json::from_str(&std::env::var(RUN_ENV).ok()?).ok()
}

pub struct Daemon {
    run: Run,
    /// Its process, once it's there.
    pid: watch::Sender<Option<i32>>,
    /// How it ended, once it has.
    ended: watch::Sender<Option<String>>,
}

impl Daemon {
    pub fn new(run: Run) -> Arc<Self> {
        Arc::new(Self { run, pid: watch::channel(None).0, ended: watch::channel(None).0 })
    }

    /// Start it. That it can't be is an end like any other.
    pub fn start(self: &Arc<Self>) {
        let mut command = match command(Path::new(PACKAGE), &self.run) {
            Ok(command) => command,
            Err(e) => return self.over(e),
        };
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(e) => return self.over(format!("{} can't be started: {e}", self.run.command[0])),
        };
        let pid = child.id().unwrap_or(0);
        info!(pid, command = ?self.run.command, "daemon started");
        mem::set_app_pid(pid);
        self.pid.send_replace(Some(pid as i32));
        let tail = Arc::default();
        let output = [
            child.stdout.take().map(|out| tokio::spawn(app::forward_output(out, "stdout", Arc::clone(&tail), None))),
            child.stderr.take().map(|out| tokio::spawn(app::forward_output(out, "stderr", tail, None))),
        ];
        let daemon = self.clone();
        tokio::spawn(async move {
            let status = child.wait().await;
            let _ = tokio::time::timeout(LAST_WORDS, async {
                for task in output.into_iter().flatten() {
                    let _ = task.await;
                }
            })
            .await;
            daemon.over(status.map_or_else(|e| e.to_string(), words));
        });
    }

    fn over(&self, how: String) {
        info!(how, "daemon ended");
        self.ended.send_replace(Some(how));
    }

    /// Resolves once it has ended, with how.
    pub async fn exited(&self) -> String {
        let mut ended = self.ended.subscribe();
        let how = ended.wait_for(Option::is_some).await.ok().and_then(|how| how.clone());
        how.unwrap_or_default()
    }

    pub fn how(&self) -> Option<String> {
        self.ended.borrow().clone()
    }

    /// Have it end: SIGTERM, and SIGKILL to it and all it started when that hasn't by the end of
    /// its grace.
    pub async fn stop(&self) {
        let Some(pid) = *self.pid.borrow() else { return };
        if self.how().is_some() {
            return;
        }
        // SAFETY: plain syscalls on a process this runtime started and hasn't seen the end of.
        unsafe { libc::kill(pid, libc::SIGTERM) };
        if tokio::time::timeout(Duration::from_secs(self.run.grace_s.into()), self.exited()).await.is_err() {
            logs::push("stderr", format!("forkrail: it hadn't ended {} s after it was told to (SIGTERM), and was killed", self.run.grace_s), None);
            // SAFETY: as above; it leads a group of its own.
            unsafe { libc::killpg(pid, libc::SIGKILL) };
            self.exited().await;
        }
    }
}

/// `exit code 1`, `SIGKILL`.
fn words(status: ExitStatus) -> String {
    match (status.code(), status.signal()) {
        (Some(code), _) => format!("exit code {code}"),
        (None, Some(signal)) => match signal {
            libc::SIGTERM => "SIGTERM".to_owned(),
            libc::SIGKILL => "SIGKILL".to_owned(),
            libc::SIGSEGV => "SIGSEGV, a crash in its own code".to_owned(),
            libc::SIGABRT => "SIGABRT".to_owned(),
            other => format!("signal {other}"),
        },
        _ => status.to_string(),
    }
}

/// The command as the app's is started, in the project as its build left it.
fn command(package: &Path, run: &Run) -> Result<Command, String> {
    let project = [FOLDER, "app"].iter().map(|f| package.join(f)).find(|f| f.is_dir()).ok_or("the deployment has no files to run it in")?;
    let dir = project.join(&run.root);
    if !dir.is_dir() {
        return Err(format!("the project has no folder {}", run.root));
    }
    let path = crate::userenv::var("PATH").unwrap_or_default();
    // What the project installed first: npm's programs of its folder and those above it, then pip's.
    let mut folders: Vec<PathBuf> = dir.ancestors().take_while(|f| f.starts_with(&project)).map(|f| f.join("node_modules/.bin")).collect();
    let python = package.join("python");
    folders.push(python.join("bin"));
    folders.retain(|f| f.is_dir());
    folders.extend(std::env::split_paths(&path));
    let name = &run.command[0];
    let program = find(&dir, &folders, name).ok_or_else(|| format!("there's no program {name:?} in the project or on this server"))?;
    // pip writes the build's own Python into its programs' first line.
    let mut command = match pythons_own(&program) {
        true => {
            let mut command = app::app_command(Path::new("python3"), &dir, "");
            command.arg(&program);
            command
        }
        false => app::app_command(&program, &dir, ""),
    };
    command.args(&run.command[1..]).process_group(0);
    match crate::userenv::var("PORT") {
        Some(port) => command.env("PORT", port),
        None => command.env_remove("PORT"),
    };
    command.env_remove(RUN_ENV);
    command.env("PATH", std::env::join_paths(&folders).map_err(|e| e.to_string())?);
    for (name, value) in [("NODE_ENV", "production"), ("PYTHONUNBUFFERED", "1")] {
        if !crate::userenv::is_set(name) {
            command.env(name, value);
        }
    }
    if python.is_dir() {
        let own = crate::userenv::var("PYTHONPATH").unwrap_or_default();
        let folders = std::env::split_paths(&own).filter(|p| !p.as_os_str().is_empty()).chain([project.clone(), python]);
        command.env("PYTHONPATH", std::env::join_paths(folders).map_err(|e| e.to_string())?);
    }
    if let Ok(cert) = std::env::var(forkrail_common::own_cert::ENV) {
        let trust = forkrail_common::own_cert::trust(&cert, &std::env::temp_dir()).map_err(|e| e.to_string())?;
        command.envs(trust.into_iter().filter(|(name, _)| !crate::userenv::is_set(name)));
    }
    Ok(command)
}

/// `name` as a shell finds it: with a slash in it from the folder it starts in, else the first of
/// that name in `folders`.
fn find(dir: &Path, folders: &[PathBuf], name: &str) -> Option<PathBuf> {
    let there = |path: &PathBuf| {
        use std::os::unix::fs::PermissionsExt;
        path.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    if name.contains('/') {
        return Some(dir.join(name)).filter(there);
    }
    folders.iter().map(|f| f.join(name)).find(there)
}

/// Whether it's a Python script that names a Python that isn't here.
fn pythons_own(program: &Path) -> bool {
    use std::io::Read;
    let mut start = Vec::new();
    let read = std::fs::File::open(program).and_then(|f| f.take(512).read_to_end(&mut start));
    let start = String::from_utf8_lossy(&start);
    let Some(line) = start.lines().next().and_then(|l| l.strip_prefix("#!")).filter(|_| read.is_ok()) else { return false };
    let interpreter = Path::new(line.split_whitespace().next().unwrap_or_default());
    !interpreter.exists() && interpreter.file_name().is_some_and(|n| n.to_string_lossy().starts_with("python"))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    fn package(files: &[(&str, &str)]) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("forkrail-daemon-{}", forkrail_common::random_hex(6)));
        for (name, text) in files {
            let path = dir.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, text).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        dir
    }

    fn run(command: &[&str], root: &str, grace_s: u32) -> Run {
        Run { command: command.iter().map(|c| (*c).to_owned()).collect(), root: root.to_owned(), grace_s }
    }

    async fn ends(daemon: &Arc<Daemon>, mut command: Command) -> String {
        let child = command.stdin(std::process::Stdio::null()).spawn().unwrap();
        daemon.pid.send_replace(child.id().map(|pid| pid as i32));
        let (daemon2, mut child) = (daemon.clone(), child);
        tokio::spawn(async move { daemon2.over(words(child.wait().await.unwrap())) });
        daemon.exited().await
    }

    #[tokio::test]
    async fn runs_in_the_project_with_its_own_programs_first() {
        let dir = package(&[
            ("daemons/jobs/node_modules/.bin/tool", "#!/bin/sh\npwd; echo \"$1 $NODE_ENV ${PORT-none}\"; exit 3\n"),
            ("daemons/node_modules/.bin/tool", "#!/bin/sh\nexit 9\n"),
            ("app/server.mjs", ""),
        ]);
        let mut found = command(&dir, &run(&["tool", "two words"], "jobs", 1)).unwrap();
        let out = found.output().await.unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains("/daemons/jobs\n") && text.contains("two words production none"), "{text}");
        assert_eq!(words(out.status), "exit code 3");
        assert!(command(&dir, &run(&["nothing-of-that-name"], "", 1)).unwrap_err().contains("no program"));
        assert!(command(&dir, &run(&["tool"], "other", 1)).unwrap_err().contains("no folder"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_python_projects_programs_run_with_the_boxs_python() {
        let dir = package(&[("app/worker.py", ""), ("python/bin/celery", "#!/gone/bin/python3.13\nprint()\n"), ("python/bin/uv", "#!/bin/sh\n")]);
        let celery = command(&dir, &run(&["celery", "-A", "app"], "", 1)).unwrap();
        let args: Vec<_> = celery.as_std().get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!((celery.as_std().get_program().to_str(), args[1..].join(" ")), (Some("python3"), "-A app".to_owned()));
        assert!(args[0].ends_with("python/bin/celery"));
        assert!(command(&dir, &run(&["uv"], "", 1)).unwrap().as_std().get_program().to_string_lossy().ends_with("python/bin/uv"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn stops_when_told_to_and_is_killed_when_it_does_not() {
        for (script, how) in [("trap 'exit 0' TERM; while :; do sleep 0.05; done", "exit code 0"), ("trap '' TERM; while :; do sleep 0.05; done", "SIGKILL")] {
            let daemon = Daemon::new(run(&["sh"], "", 1));
            let mut command = Command::new("sh");
            command.args(["-c", script]).process_group(0);
            let stopping = daemon.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(300)).await;
                stopping.stop().await;
            });
            assert_eq!(ends(&daemon, command).await, how);
        }
    }
}
