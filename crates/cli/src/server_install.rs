//! `forkrail install root@SERVER`: forkrail on a server of one's own, over the person's own SSH; and
//! `forkrail install here`, on this very machine. What it does there is deploy/server/install.sh, the
//! script `curl … | sh` runs on the server itself; here it only gets there, with this version's number,
//! and its output is shown as it comes.
//!
//! `ssh` is the computer's own, so keys, agents, `~/.ssh/config` and its questions work as always.
//! Nothing here reads a key or a password. The setup page does the same with the pieces below
//! (server_setup.rs).

use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use tokio::process::Command;

use crate::askpass::Asker;
use crate::install::{download, valid_domain};
use crate::package::TempDir;

pub(crate) const SCRIPT: &str = include_str!("../../../deploy/server/install.sh");

/// In a domain's place: back to ports of the server's address (setup.sh knows it too).
const NO_DOMAIN: &str = "none";

pub struct Options {
    /// As `ssh` takes it: `root@203.0.113.7`, `ada@example.com`, or a name from its config.
    pub server: String,
    /// The domain apps get names under. Kept from the first time when it isn't said again.
    pub domain: Option<String>,
    pub check_only: bool,
    /// A release's file (deploy/server/pack.sh), copied over in place of the published one.
    pub release: Option<PathBuf>,
    /// For a server that another one's apps move to (server_move.rs): nothing to open there yet.
    pub for_move: bool,
    /// A code from Forkrail Cloud, which the server is connected to afterwards.
    pub cloud: Option<String>,
}

/// Whether `server` is a name for `ssh` and nothing else: it's an argument of its own there, and
/// one with a dash in front would be an option.
pub(crate) fn valid_server(server: &str) -> bool {
    !server.is_empty() && !server.starts_with(['-', '@']) && !server.ends_with('@') && server.bytes().all(|b| b.is_ascii_alphanumeric() || b"@._-:[]%".contains(&b))
}

/// The one connection everything goes over, so that a password or a passphrase is asked for once.
pub(crate) struct Ssh<'a> {
    server: &'a str,
    /// Where the connection's socket is, for this user alone.
    pub(crate) shared: TempDir,
    /// The server has answered over it: a failure after that isn't about signing in.
    made: AtomicBool,
    /// Who answers what it asks, when that isn't the terminal.
    asker: Option<Asker>,
    /// Where its sshd listens, when that isn't what ssh takes by itself.
    port: Option<u16>,
}

impl<'a> Ssh<'a> {
    pub(crate) fn new(server: &'a str) -> Result<Self> {
        if !valid_server(server) {
            bail!("{server:?} isn't a server ssh can go to: say USER@ADDRESS, such as root@203.0.113.7");
        }
        Ok(Self { server, shared: private_folder()?, made: AtomicBool::new(false), asker: None, port: None })
    }

    /// The same at `port`, with `asker` for its questions.
    pub(crate) fn asking(server: &'a str, port: Option<u16>, asker: &Asker) -> Result<Self> {
        let mut ssh = Self::new(server)?;
        (ssh.port, ssh.asker) = (port, Some(asker.clone()));
        Ok(ssh)
    }

    /// It got there.
    pub(crate) fn made(&self) {
        self.made.store(true, Ordering::Relaxed);
    }

    pub(crate) fn command(&self, terminal: bool) -> Command {
        self.command_with(terminal, &[])
    }

    /// The same, with `options` of ssh's own: they go before the server's name.
    pub(crate) fn command_with(&self, terminal: bool, options: &[&str]) -> Command {
        let mut ssh = Command::new("ssh");
        if let Some(asker) = &self.asker {
            asker.answers(&mut ssh);
            // The page says when nothing answers; it doesn't wait for minutes.
            ssh.args(["-o", "ConnectTimeout=15"]);
        }
        if let Some(port) = self.port {
            ssh.args(["-p", &port.to_string()]);
        }
        // Windows' own has no shared connections.
        if cfg!(unix) {
            // Somebody at the page may take a while over what it shows.
            let kept = if self.asker.is_some() { "ControlPersist=1800" } else { "ControlPersist=60" };
            ssh.arg("-o").arg(format!("ControlPath={}", self.shared.path().join("ssh").display())).args(["-o", "ControlMaster=auto", "-o", kept]);
        }
        ssh.args(["-o", "ServerAliveInterval=15"]).arg(if terminal { "-t" } else { "-T" }).args(options).args(["--", self.server]);
        ssh
    }

    /// Run `script` on the server with `input`, and what it says.
    pub(crate) async fn ask(&self, script: &str, input: Stdio) -> Result<String> {
        // (`output` would keep what ssh says of a server that it can't sign in to.)
        let asked = self.command(false).arg(script).stdin(input).stdout(Stdio::piped()).stderr(Stdio::inherit()).spawn().context("running ssh")?;
        let out = asked.wait_with_output().await.context("running ssh")?;
        if out.status.code() == Some(LOST) {
            return Err(if self.made.load(Ordering::Relaxed) { lost(self.server) } else { never_made(self.server) });
        }
        self.made();
        if !out.status.success() {
            bail!("{}: ssh ended with {}", self.server, out.status);
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    }
}

impl Ssh<'_> {
    /// Run `script` there while this ends, without a word and for a few seconds at most. Only over the
    /// connection that's there: nobody is asked for anything any more.
    pub(crate) fn last(&self, script: &str) {
        if !cfg!(unix) || !self.made.load(Ordering::Relaxed) {
            return;
        }
        let path = self.shared.path().join("ssh");
        let run = std::process::Command::new("ssh")
            .arg("-o")
            .arg(format!("ControlPath={}", path.display()))
            .args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=5", "--", self.server, script])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        let Ok(mut run) = run else { return };
        let until = std::time::Instant::now() + Duration::from_secs(5);
        while matches!(run.try_wait(), Ok(None)) {
            if std::time::Instant::now() > until {
                let _ = run.kill();
                let _ = run.wait();
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Ssh<'_> {
    fn drop(&mut self) {
        if cfg!(unix) {
            let path = self.shared.path().join("ssh");
            let _ = std::process::Command::new("ssh").arg("-o").arg(format!("ControlPath={}", path.display())).args(["-O", "exit", "--", self.server]).stdout(Stdio::null()).stderr(Stdio::null()).status();
        }
    }
}

/// What ssh ends with when the connection failed, not what ran over it.
pub(crate) const LOST: i32 = 255;

/// The connection ended before what ran over it.
fn lost(server: &str) -> anyhow::Error {
    anyhow!("the connection to {server} was lost; run the same command again, it carries on from what's there")
}

fn never_made(server: &str) -> anyhow::Error {
    anyhow!("ssh couldn't sign in to {server}: what it says is above. `ssh {server}` has to work first, by a key or a password; without a name in front of the address, ssh takes your own")
}

/// `value` as one word of a shell's command.
pub(crate) fn word(value: &str) -> String {
    format!("'{}'", value.replace('\'', r"'\''"))
}

/// What setup.sh can be told besides, taken along when this computer's environment has it.
const TOLD: [&str; 4] = ["FORKRAIL_ADDRESS", "FORKRAIL_ACME_STAGING", "FORKRAIL_TOOLS_FROM", MARKS];

/// Has the scripts say what they do in lines for a program too.
pub(crate) const MARKS: &str = "FORKRAIL_MARKS";

/// The script with what it's told, from the folder it's in: a line for a shell.
pub(crate) fn script(o: &Options, folder: &str, told: impl Fn(&str) -> Option<String>) -> String {
    let mut vars = vec![format!("FORKRAIL_VERSION={}", download::version())];
    vars.extend(TOLD.iter().filter_map(|name| Some(format!("{name}={}", told(name)?))));
    vars.extend(o.domain.as_ref().map(|d| format!("FORKRAIL_BASE_DOMAIN={d}")));
    if o.check_only {
        vars.push("FORKRAIL_CHECK=1".to_owned());
    }
    if o.release.is_some() && !o.check_only {
        vars.push(format!("FORKRAIL_SERVER_RELEASE={folder}/release.tar.gz"));
    }
    if o.for_move {
        vars.push("FORKRAIL_FOR_MOVE=1".to_owned());
    }
    vars.extend(o.cloud.as_ref().filter(|_| !o.check_only).map(|code| format!("FORKRAIL_CLOUD={code}")));
    let vars: Vec<String> = vars.iter().map(|v| word(v)).collect();
    format!("env {} sh {}", vars.join(" "), word(&format!("{folder}/install.sh")))
}

/// What's run there for a person at a terminal: as root, and the folder goes with its end.
fn command(o: &Options, folder: &str, told: impl Fn(&str) -> Option<String>) -> String {
    let run = script(o, folder, told);
    // Who isn't root is asked for their password by sudo, in the terminal.
    format!("if [ \"$(id -u)\" = 0 ]; then {run}; else sudo {run}; fi; ended=$?; rm -rf {}; exit $ended", word(folder))
}

/// Whether `code` can be one of Forkrail Cloud's for a server: which one, and its secret.
pub fn whole_code(code: &str) -> bool {
    code.split_once('-').is_some_and(|(server, secret)| server.starts_with("srv") && secret.len() >= 32 && code.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
}

/// Whether what was asked for makes sense, before anybody goes anywhere.
fn sensible(o: &Options) -> Result<()> {
    if let Some(domain) = o.domain.as_deref().filter(|d| !valid_domain(d) && *d != NO_DOMAIN) {
        bail!("{domain:?} isn't a domain: say one you own, such as apps.example.com, or {NO_DOMAIN} to go back to the server's address");
    }
    if let Some(release) = o.release.as_deref().filter(|r| !r.is_file()) {
        bail!("{} isn't a release's file (forkrail-server-linux-….tar.gz)", release.display());
    }
    if o.cloud.as_deref().is_some_and(|code| !whole_code(code)) {
        bail!("that isn't a whole code: copy the command from Forkrail Cloud again");
    }
    Ok(())
}

/// Makes a folder for the script on the server and puts it there from its input, then says where.
pub(crate) const FOLDER: &str = "umask 077 && d=$(mktemp -d /var/tmp/forkrail-ssh.XXXXXX) && cat > \"$d/install.sh\" && echo \"$d\"";

pub(crate) fn is_folder(said: &str) -> bool {
    said.strip_prefix("/var/tmp/forkrail-ssh.").is_some_and(|rest| rest.bytes().all(|b| b.is_ascii_alphanumeric()))
}

/// `to` is `from`'s file too.
pub(crate) fn link(from: &Path, to: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    return std::os::unix::fs::symlink(from, to);
    #[cfg(not(unix))]
    std::fs::copy(from, to).map(drop)
}

/// `forkrail install here`.
pub async fn install_here(o: Options) -> Result<()> {
    sensible(&o)?;
    let folder = private_folder()?;
    std::fs::write(folder.path().join("install.sh"), SCRIPT)?;
    let release = o.release.as_deref().map(std::fs::canonicalize).transpose()?;
    if let Some(release) = &release {
        link(release, &folder.path().join("release.tar.gz"))?;
    }
    let run = script(&o, &folder.path().display().to_string(), |name| std::env::var(name).ok());
    let status = Command::new("sh").arg("-c").arg(format!("if [ \"$(id -u)\" = 0 ]; then {run}; else sudo {run}; fi")).status().await.context("running the setup")?;
    if !status.success() {
        bail!("this machine wasn't set up: what's wrong is above");
    }
    Ok(())
}

pub async fn install(o: Options) -> Result<()> {
    let ssh = Ssh::new(&o.server)?;
    sensible(&o)?;
    println!("Connecting to {}…", o.server);
    let local = ssh.shared.path().join("install.sh");
    std::fs::write(&local, SCRIPT)?;
    let folder = ssh.ask(FOLDER, std::fs::File::open(&local)?.into()).await?;
    if !is_folder(&folder) {
        bail!("{} answered something unexpected: {folder:?}. Does its shell print something when it starts?", o.server);
    }
    if let Some(release) = o.release.as_deref().filter(|_| !o.check_only) {
        copy(&ssh, release, &folder).await?;
    }
    let status = ssh.command(std::io::stdin().is_terminal()).arg(command(&o, &folder, |name| std::env::var(name).ok())).status().await.context("running ssh")?;
    match status.code() {
        Some(0) => {
            if !o.check_only && !o.for_move {
                reached(&o.server, o.domain.as_deref()).await;
            }
            Ok(())
        }
        Some(LOST) => Err(lost(&o.server)),
        _ => bail!("{} wasn't set up: what's wrong is above", o.server),
    }
}

/// The ports visitors, the dashboard and file storage are at.
const PORTS: [u16; 4] = [80, 443, 4747, 4748];

/// Which of forkrail's ports don't answer from this computer.
pub(crate) async fn closed(address: &str) -> Vec<u16> {
    let tries = PORTS.map(|port| async move {
        let answer = tokio::time::timeout(Duration::from_secs(8), tokio::net::TcpStream::connect((address, port))).await;
        (!matches!(answer, Ok(Ok(_)))).then_some(port)
    });
    futures_util::future::join_all(tries).await.into_iter().flatten().collect()
}

/// What a firewall in front of a server must let in, in one with a domain and in one without.
pub(crate) const fn open(domain: bool) -> &'static str {
    if domain { "80, 443, 4747 and 4748 (TCP), and 53 (TCP and UDP)" } else { "80, 443, 4747, 4748, 5001-5999 and 20000-29999 (all TCP)" }
}

/// Say so when forkrail runs there, but nobody gets to it: a provider's firewall in front of the server
/// can't be seen from the server.
async fn reached(server: &str, domain: Option<&str>) {
    // The address behind a name in ssh's own config.
    let said = Command::new("ssh").args(["-G", "--", server]).stdin(Stdio::null()).stderr(Stdio::null()).output().await;
    let said = said.map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
    let Some(address) = said.lines().find_map(|l| l.strip_prefix("hostname ")) else { return };
    let closed = closed(address).await;
    if !closed.is_empty() {
        let ports = closed.iter().map(u16::to_string).collect::<Vec<_>>().join(", ");
        // One that's kept as it was has said so itself, with its ports.
        let open = open(domain.is_some_and(|d| d != "none"));
        println!("\nFrom this computer, {address} doesn't answer on {ports}. If your provider has a firewall in front of the server, let in {open}.");
    }
}

/// What setup.sh left for this.
const UNINSTALL: &str = "/usr/local/lib/forkrail/uninstall.sh";

/// `forkrail uninstall` on the server itself: everything goes, once its name is typed.
pub async fn uninstall(yes: bool) -> Result<()> {
    let name = std::fs::read_to_string("/proc/sys/kernel/hostname").context("this server's name")?;
    let name = name.trim();
    eprintln!("This deletes forkrail from this server ({name}): every app and its versions, their settings and data kept here, the logs, and forkrail itself.");
    if !yes {
        eprint!("Type the server's name ({name}) to go on: ");
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        if line.trim() != name {
            bail!("nothing was deleted");
        }
    }
    if !Command::new("bash").arg(UNINSTALL).status().await.with_context(|| format!("running {UNINSTALL}"))?.success() {
        bail!("something is left: what's wrong is above. `bash {UNINSTALL}` tries again");
    }
    Ok(())
}

pub(crate) async fn copy(ssh: &Ssh<'_>, release: &Path, folder: &str) -> Result<()> {
    let bytes = std::fs::metadata(release)?.len();
    println!("Copying the release ({} MB)…", bytes >> 20);
    ssh.ask(&receive(folder, bytes), std::fs::File::open(release)?.into()).await.map(drop)
}

/// What takes the release in on the server. A connection that's lost ends it early without a word, and
/// this goes on: a copy cut short is deleted with its folder, as nobody comes back for it.
fn receive(folder: &str, bytes: u64) -> String {
    let file = word(&format!("{folder}/release.tar.gz"));
    format!("cat > {file}; if [ \"$(wc -c < {file})\" -ne {bytes} ]; then rm -rf {}; exit 1; fi", word(folder))
}

/// A folder only this user can go into. A socket's path has little room, and macOS's own folder
/// for temporary files takes most of it.
pub(crate) fn private_folder() -> Result<TempDir> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        let path = PathBuf::from(format!("/tmp/forkrail-{}", forkrail_common::random_hex(8)));
        std::fs::DirBuilder::new().mode(0o700).create(&path).with_context(|| format!("creating {}", path.display()))?;
        Ok(TempDir::at(path))
    }
    #[cfg(not(unix))]
    TempDir::new("server")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_server_is_a_name_and_never_an_option() {
        for good in ["root@203.0.113.7", "ada@example.com", "forkrail-test", "root@[2001:db8::1]", "root@fe80::1%eth0"] {
            assert!(valid_server(good), "{good}");
        }
        for bad in ["", "root@", "@host", "-oProxyCommand=x", "root@a b", "a;b", "$(x)", "a`b`", "a'b", "a\nb", "a/b"] {
            assert!(!valid_server(bad), "{bad}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_copy_cut_short_is_deleted_there() {
        use std::io::Write;
        for (sent, stays) in [("whole", true), ("who", false)] {
            let folder = private_folder().unwrap();
            let mut sh = std::process::Command::new("sh").arg("-c").arg(receive(folder.path().to_str().unwrap(), 5)).stdin(Stdio::piped()).spawn().unwrap();
            sh.stdin.take().unwrap().write_all(sent.as_bytes()).unwrap();
            assert_eq!((sh.wait().unwrap().success(), folder.path().exists()), (stays, stays), "{sent}");
        }
    }

    #[test]
    fn what_runs_there_says_the_version_and_only_what_was_asked() {
        let mut o = Options { server: "a".into(), domain: None, check_only: true, release: Some("/x".into()), for_move: false, cloud: Some(format!("srv0123456789abcdef-{}", "ab".repeat(20))) };
        let checks = command(&o, "/var/tmp/forkrail-ssh.abc", |_| None);
        assert!(checks.contains(&format!("'FORKRAIL_VERSION={}'", download::version())) && checks.contains("'FORKRAIL_CHECK=1'") && !checks.contains("RELEASE") && !checks.contains("CLOUD"));
        assert!(!checks.contains("BASE_DOMAIN"), "the server keeps its own");
        o.check_only = false;
        o.domain = Some("apps.example.com".into());
        let whole = command(&o, "/var/tmp/forkrail-ssh.abc", |name| (name == "FORKRAIL_ADDRESS").then(|| "203.0.113.7".to_owned()));
        assert!(whole.contains("'FORKRAIL_ADDRESS=203.0.113.7'") && !whole.contains("STAGING"), "{whole}");
        assert!(whole.contains("'FORKRAIL_BASE_DOMAIN=apps.example.com'") && whole.contains("'FORKRAIL_SERVER_RELEASE=/var/tmp/forkrail-ssh.abc/release.tar.gz'"));
        assert!(whole.contains("'FORKRAIL_CLOUD=srv0123456789abcdef-abab") && sensible(&Options { release: None, ..o }).is_ok());
        for code in ["", "srv0123456789abcdef", "srv0123456789abcdef-ab", "srv0123456789abcdef-$(reboot)$(reboot)$(reboot)$(reboot)"] {
            assert!(!whole_code(code), "{code}");
        }
        assert_eq!(word("a'b"), r"'a'\''b'");
    }
}
