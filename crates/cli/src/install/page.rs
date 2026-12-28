//! The installer's page: on a computer with a browser, `forkrail install` asks its questions and
//! shows its progress on a page served from this machine (127.0.0.1, on a port of its own), while
//! the terminal prints the same. On a server over SSH, or with `--terminal`, it all stays in the
//! terminal.
//!
//! It asks first where forkrail goes ([`Place`]). An install on AWS shows what happens by its events;
//! one on a server (crates/cli/src/server_setup.rs) by what it gives [`Page::show`], and hears what the
//! person does from [`Page::commands`]. What `ssh` asks meanwhile is asked here too (askpass.rs).
//!
//! Only this browser can use the page: its address holds a random key, and the answers must come
//! with that key in a header, which a page from another site can't send to this one.
//!
//! The Mac app (deploy/macos) shows the page in a window of its own instead: it runs the installer
//! with `FORKRAIL_PAGE_IN_WINDOW=1`, which prints the page's address on stdout as
//! `FORKRAIL_PAGE_URL=<url>` rather than opening a browser.

use std::convert::Infallible;
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::{Notify, mpsc, oneshot};

use super::Event;
use super::checks::Verdict;
use crate::askpass::{self, Asker};

/// What the page asks for, with what it suggests.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Questions {
    /// The region suggested (or fixed), and the ones to pick from.
    pub region: String,
    pub regions: Vec<Region>,
    /// What the install costs a day, for the page to say.
    pub price: String,
    pub domain: String,
    pub email: String,
    /// Whether a Cloudflare token is needed (an earlier run may have stored it).
    pub token: bool,
    /// An earlier run stored one: a new one replaces it, and none keeps it.
    pub token_saved: bool,
    pub token_page: String,
    /// An earlier run started here, with this region and domain: changing either starts over.
    pub started: bool,
    /// The install has finished: its region and domain stay as they are.
    pub fixed: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct Region {
    pub code: String,
    pub name: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Answers {
    pub region: String,
    pub domain: String,
    #[serde(default)]
    pub email: String,
    #[serde(default)]
    pub token: String,
    /// The person saw that their new region or domain starts the install over, and went on.
    #[serde(default)]
    pub start_over: bool,
}

impl Answers {
    /// The domain as given, without a final dot, in lower case.
    pub fn domain(&self) -> String {
        self.domain.trim().trim_end_matches('.').to_ascii_lowercase()
    }

    /// Whether these answers move a started install to another region or domain.
    pub fn moves(&self, questions: &Questions) -> bool {
        questions.started && !questions.fixed && (self.region.trim() != questions.region || (!questions.domain.is_empty() && self.domain() != questions.domain))
    }
}

/// Where forkrail goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Place {
    /// A server of one's own.
    Server,
    /// One's own AWS account.
    Aws,
}

/// What the person does on a server's side of the page.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "do", rename_all = "lowercase")]
pub enum Command {
    /// Go to this server, or to this computer when it's `here`.
    Connect {
        #[serde(default)]
        address: String,
        #[serde(default)]
        user: String,
        #[serde(default)]
        port: String,
        #[serde(default)]
        here: bool,
    },
    /// Look at it again.
    Check,
    /// Another server, please.
    Leave,
    Install {
        /// Empty for none.
        #[serde(default)]
        domain: String,
    },
}

/// Something `ssh` or `sudo` asks.
struct Asked {
    id: u64,
    question: String,
    kind: String,
    answer: oneshot::Sender<Option<String>>,
}

#[derive(Default)]
struct State {
    /// The question where forkrail goes is open.
    choosing: Option<oneshot::Sender<Place>>,
    place: Option<Place>,
    /// Nothing was changed yet, so another place can still be picked.
    may_leave: bool,
    left: Arc<Notify>,
    /// The server's side of the page, as it is now.
    server: Option<Value>,
    commands: Option<mpsc::UnboundedSender<Command>>,
    asked: Vec<Asked>,
    asked_before: u64,
    /// What was answered, by its question, until the installer ends or goes to another server.
    given: Vec<(String, String)>,
    /// Those got somebody in, so the same question again needs nobody.
    accepted: bool,
    questions: Option<Questions>,
    answers: Option<oneshot::Sender<Answers>>,
    /// What was answered, without the token: for a page opened again.
    answered: Option<Value>,
    events: Vec<Value>,
    done: bool,
    /// The page has read the end.
    shown: bool,
}

/// The running page.
#[derive(Clone)]
pub struct Page {
    state: Arc<Mutex<State>>,
    pub url: String,
    asker: Asker,
}

/// Set by the Mac app, which shows the page in its own window.
pub const IN_WINDOW_ENV: &str = "FORKRAIL_PAGE_IN_WINDOW";
/// The line the installer prints for the Mac app when the install has ended, either way
/// (deploy/macos/Forkrail/main.swift).
pub const ENDED_LINE: &str = "FORKRAIL_INSTALL_ENDED";
/// The same once something is being changed: closing the window asks first from then on.
pub const BEGUN_LINE: &str = "FORKRAIL_INSTALL_BEGUN";
/// The line the app reads the page's address from.
pub const WINDOW_LINE: &str = "FORKRAIL_PAGE_URL=";

pub fn in_window() -> bool {
    std::env::var_os(IN_WINDOW_ENV).is_some_and(|v| v == "1")
}

/// A line for the Mac app, if it's there.
fn tell_window(line: &str) {
    if in_window() {
        use std::io::Write as _;
        let mut out = std::io::stdout();
        let _ = writeln!(out, "{line}").and_then(|()| out.flush());
    }
}

/// Whether this machine has a browser for the page: a Mac or Windows, or Linux with a display,
/// and not a session over SSH.
pub fn desktop() -> bool {
    if in_window() {
        return true;
    }
    let ssh = std::env::var_os("SSH_CONNECTION").is_some() || std::env::var_os("SSH_TTY").is_some();
    let display = cfg!(target_os = "macos") || cfg!(target_os = "windows") || std::env::var_os("DISPLAY").is_some() || std::env::var_os("WAYLAND_DISPLAY").is_some();
    display && !ssh
}

impl Page {
    /// Serves the page and opens it in the browser; None if the browser couldn't be opened.
    pub async fn open() -> Option<Page> {
        let page = Page::serve().await?;
        if in_window() {
            tell_window(&format!("{WINDOW_LINE}{}", page.url));
            return Some(page);
        }
        crate::github::open_browser(&page.url).then_some(page)
    }

    async fn serve() -> Option<Page> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.ok()?;
        let port = listener.local_addr().ok()?.port();
        let key = forkrail_common::random_hex(16);
        let asker = Asker { at: format!("127.0.0.1:{port}"), key: forkrail_common::random_hex(16) };
        let page = Page { state: Arc::default(), url: format!("http://127.0.0.1:{port}/?k={key}"), asker: asker.clone() };
        let state = page.state.clone();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else { return };
                let (state, key, ask_key) = (state.clone(), key.clone(), asker.key.clone());
                tokio::spawn(async move {
                    let service = service_fn(move |request: Request<Incoming>| {
                        let (state, key, ask_key) = (state.clone(), key.clone(), ask_key.clone());
                        async move { Ok::<_, Infallible>(answer(request, &state, &key, &ask_key).await) }
                    });
                    let _ = hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(stream), service).await;
                });
            }
        });
        Some(page)
    }

    /// Start on `place`, or ask for one. What an earlier one left on the page is gone.
    pub async fn place(&self, place: Option<Place>) -> Option<Place> {
        let asking = {
            let mut state = self.lock();
            *state = State { may_leave: true, place, left: state.left.clone(), asked_before: state.asked_before, ..State::default() };
            if place.is_some() {
                return place;
            }
            let (send, receive) = oneshot::channel();
            state.choosing = Some(send);
            receive
        };
        asking.await.ok()
    }

    /// Resolves when the person wants another place after all, which they can until [`Self::stay`].
    pub async fn left(&self) {
        let left = self.lock().left.clone();
        left.notified().await;
    }

    /// Something changes from here on.
    pub fn stay(&self) {
        self.lock().may_leave = false;
        tell_window(BEGUN_LINE);
    }

    /// It's all there, and what the installer still looks at can be left.
    pub fn over(&self) {
        tell_window(ENDED_LINE);
    }

    /// Show this on the server's side.
    pub fn show(&self, server: &impl Serialize) {
        self.lock().server = serde_json::to_value(server).ok();
    }

    /// What the person does there, from now on.
    pub fn commands(&self) -> mpsc::UnboundedReceiver<Command> {
        let (send, receive) = mpsc::unbounded_channel();
        self.lock().commands = Some(send);
        receive
    }

    /// Who answers what `ssh` asks.
    pub fn asker(&self) -> &Asker {
        &self.asker
    }

    /// Ask something as `ssh` would. None when it isn't answered.
    pub async fn question(&self, question: &str) -> Option<String> {
        let answer = put(&self.state, question.to_owned(), String::new());
        answer.await.ok().flatten()
    }

    /// What was answered so far got in: a connection made again asks the page for nothing. (Windows' own
    /// `ssh` makes one for each thing it does.)
    pub fn keep_answers(&self) {
        self.lock().accepted = true;
    }

    pub fn forget_answers(&self) {
        let mut state = self.lock();
        state.given.clear();
        state.accepted = false;
    }

    /// Whoever asked has gone.
    pub fn unask(&self) {
        self.lock().asked.clear();
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().expect("page state")
    }

    /// Asks the page's questions and waits for the answers (the person's go ahead, too).
    pub async fn ask(&self, questions: Questions) -> Option<Answers> {
        let (send, receive) = oneshot::channel();
        {
            let mut state = self.state.lock().expect("page state");
            state.questions = Some(questions);
            state.answers = Some(send);
        }
        receive.await.ok()
    }

    pub fn event(&self, event: &Event) {
        let mut value = event_json(event);
        // When it happened, for the page's clocks.
        value["at"] = json!(super::now_ms());
        let mut state = self.state.lock().expect("page state");
        state.events.push(value);
    }

    /// The install ended (either way): the page stops asking for news after it has shown it. In
    /// the Mac app's window, the app hears it too: closing it now stops nothing.
    pub fn finish(&self) {
        self.state.lock().expect("page state").done = true;
        self.over();
    }

    /// Waits until the page has read the end, or `longest`.
    pub async fn shown(&self, longest: std::time::Duration) {
        let until = tokio::time::Instant::now() + longest;
        while !self.state.lock().expect("page state").shown && tokio::time::Instant::now() < until {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
    }
}

fn event_json(event: &Event) -> Value {
    match event {
        Event::Note { step, text } => json!({"kind": "note", "text": text, "step": step}),
        Event::Account { account, arn } => json!({"kind": "account", "account": account, "who": super::who(arn)}),
        Event::GitHubReady { name, url } => json!({"kind": "github", "name": name, "url": url}),
        Event::Check(check) => json!({
            "kind": "check", "name": check.name, "detail": check.detail, "fix": check.fix, "link": check.link,
            "verdict": match check.verdict { Verdict::Pass => "pass", Verdict::Warn => "warn", Verdict::Fail => "fail" },
        }),
        Event::Plan(steps) => json!({
            "kind": "plan",
            "steps": steps.iter().map(|(id, title)| json!({"id": id, "title": title, "about": super::steps::about(id), "est": super::steps::estimate(id), "needs": super::steps::needs(id)})).collect::<Vec<_>>(),
        }),
        Event::Started(id) => json!({"kind": "started", "id": id}),
        Event::Finished { id, skipped, secs } => json!({"kind": "finished", "id": id, "skipped": skipped, "secs": secs}),
        Event::Failed(p) => json!({"kind": "failed", "step": p.step, "action": p.action, "said": super::problem::brief(&p.said), "cause": p.cause, "fix": p.fix, "link": p.link}),
        Event::Open { url, why } => json!({"kind": "open", "url": url, "why": why}),
        Event::Installed { dashboard } => json!({"kind": "installed", "dashboard": dashboard}),
    }
}

/// Put a question on the page, for its answer.
fn put(state: &Mutex<State>, question: String, kind: String) -> oneshot::Receiver<Option<String>> {
    let (answer, receive) = oneshot::channel();
    let mut state = state.lock().expect("page state");
    state.asked_before += 1;
    let id = state.asked_before;
    state.asked.push(Asked { id, question, kind, answer });
    receive
}

/// Longer than anything `ssh` asks.
const MOST: usize = 16 * 1024;

async fn body(request: Request<Incoming>) -> Option<Bytes> {
    http_body_util::Limited::new(request.into_body(), MOST).collect().await.ok().map(|b| b.to_bytes())
}

async fn answer(request: Request<Incoming>, state: &Mutex<State>, key: &str, ask_key: &str) -> Response<Full<Bytes>> {
    let respond = |status: StatusCode, kind: &str, body: Bytes| {
        Response::builder()
            .status(status)
            .header("content-type", kind)
            .header("cache-control", "no-store")
            .header("x-frame-options", "DENY")
            .header("content-security-policy", "default-src 'self'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; frame-ancestors 'none'")
            .body(Full::new(body))
            .expect("a response")
    };
    let json_response = |value: Value| respond(StatusCode::OK, "application/json", Bytes::from(value.to_string()));
    let header = |name: &str| request.headers().get(name).and_then(|v| v.to_str().ok()).map(str::to_owned);
    let keyed = header("x-forkrail-key").as_deref() == Some(key);
    let asks = header(askpass::KEY_HEADER).as_deref() == Some(ask_key);
    let kind = header(askpass::KIND_HEADER).unwrap_or_default();
    let ok = || json_response(json!({"ok": true}));
    let bad = |said: &'static str| respond(StatusCode::BAD_REQUEST, "text/plain", Bytes::from_static(said.as_bytes()));
    match (request.method(), request.uri().path()) {
        (&Method::GET, "/") => {
            let given = request.uri().query().unwrap_or_default().split('&').any(|pair| pair == format!("k={key}"));
            if given {
                respond(StatusCode::OK, "text/html; charset=utf-8", Bytes::from_static(HTML.as_bytes()))
            } else {
                respond(StatusCode::FORBIDDEN, "text/plain", Bytes::from_static(b"Open the address the installer printed."))
            }
        }
        (&Method::GET, "/state") if keyed => {
            let mut state = state.lock().expect("page state");
            state.shown |= state.done;
            let asking = state.answers.is_some();
            state.asked.retain(|a| !a.answer.is_closed());
            let asked = state.asked.first().map(|a| json!({"id": a.id, "question": a.question, "kind": a.kind}));
            json_response(json!({
                "place": state.place, "choosing": state.choosing.is_some(), "may_leave": state.may_leave, "here": super::HERE, "command": super::SERVER_COMMAND,
                "server": state.server, "asked": asked,
                "questions": state.questions, "asking": asking, "answered": state.answered, "events": state.events, "done": state.done, "window": in_window(),
            }))
        }
        (&Method::POST, "/place") if keyed => {
            #[derive(Deserialize)]
            struct Picked {
                /// None goes back to the question.
                place: Option<Place>,
            }
            let Some(picked) = body(request).await.and_then(|b| serde_json::from_slice::<Picked>(&b).ok()) else { return bad("not a place") };
            let mut held = state.lock().expect("page state");
            match picked.place {
                Some(place) => {
                    let Some(asking) = held.choosing.take() else { return bad("that's picked already") };
                    held.place = Some(place);
                    let _ = asking.send(place);
                }
                None if held.may_leave && held.place.take().is_some() => held.left.notify_one(),
                None => return bad("it has started, so it can't be changed any more"),
            }
            ok()
        }
        (&Method::POST, "/server") if keyed => {
            let Some(mut command) = body(request).await.and_then(|b| serde_json::from_slice::<Command>(&b).ok()) else { return bad("not something the installer knows") };
            if let Command::Install { domain } = &mut command {
                *domain = domain.trim().trim_end_matches('.').to_ascii_lowercase();
                if !domain.is_empty() && !super::valid_domain(domain) {
                    return bad("That isn't a domain: give one like apps.example.com, without https:// or a path.");
                }
            }
            match &state.lock().expect("page state").commands {
                Some(commands) if commands.send(command).is_ok() => ok(),
                _ => bad("the installer isn't there any more"),
            }
        }
        // What the person answers to `ssh`; without an answer, they'd rather not.
        (&Method::POST, "/answer") if keyed => {
            #[derive(Deserialize)]
            struct Answered {
                id: u64,
                answer: Option<String>,
            }
            let Some(given) = body(request).await.and_then(|b| serde_json::from_slice::<Answered>(&b).ok()) else { return bad("not an answer") };
            let mut held = state.lock().expect("page state");
            let Some(at) = held.asked.iter().position(|a| a.id == given.id) else { return bad("nobody asks that any more") };
            let asked = held.asked.remove(at);
            held.given.retain(|(question, _)| *question != asked.question);
            if let Some(answer) = &given.answer {
                held.given.push((asked.question, answer.clone()));
            }
            let _ = asked.answer.send(given.answer);
            ok()
        }
        (&Method::POST, askpass::PATH) if asks => {
            let Some(question) = body(request).await.and_then(|b| String::from_utf8(b.into()).ok()) else { return bad("not a question") };
            let known = {
                let held = state.lock().expect("page state");
                held.given.iter().find(|(asked, _)| held.accepted && *asked == question).map(|(_, answer)| answer.clone())
            };
            let answer = match known {
                Some(answer) => Ok(Some(answer)),
                None => put(state, question, kind).await,
            };
            match answer {
                Ok(Some(answer)) => respond(StatusCode::OK, "text/plain; charset=utf-8", Bytes::from(answer)),
                _ => respond(StatusCode::GONE, "text/plain", Bytes::from_static(b"no answer")),
            }
        }
        (&Method::POST, "/answers") if keyed => {
            let Some(answers) = body(request).await.and_then(|b| serde_json::from_slice::<Answers>(&b).ok()) else { return bad("not the page's answers") };
            let questions = state.lock().expect("page state").questions.clone().unwrap_or_default();
            if let Err(said) = check_answers(&answers, &questions) {
                return respond(StatusCode::BAD_REQUEST, "text/plain", Bytes::from(said));
            }
            let mut held = state.lock().expect("page state");
            match held.answers.take() {
                Some(sender) => {
                    held.may_leave = false;
                    held.answered = Some(json!({"domain": answers.domain(), "region": answers.region.trim(), "email": answers.email.trim()}));
                    drop(held);
                    tell_window(BEGUN_LINE);
                    let _ = sender.send(answers);
                    json_response(json!({"ok": true}))
                }
                None => respond(StatusCode::CONFLICT, "text/plain", Bytes::from_static(b"the installer isn't asking anything now")),
            }
        }
        _ => respond(StatusCode::NOT_FOUND, "text/plain", Bytes::from_static(b"not found")),
    }
}

/// What's wrong with the page's answers, in words for the page: a region from the list, a domain,
/// an email that looks like one. A finished install's region and domain aren't the page's to
/// change, and a started one's change only with the person's go ahead to start over.
fn check_answers(answers: &Answers, questions: &Questions) -> Result<(), String> {
    if !questions.fixed {
        if !super::REGIONS.iter().any(|(code, _)| *code == answers.region.trim()) {
            return Err("Pick a region from the list.".into());
        }
        if !super::valid_domain(&answers.domain()) {
            return Err("That isn't a domain: give one like example.com, without https:// or a path.".into());
        }
        if answers.moves(questions) && !answers.start_over {
            return Err("A new domain or region starts the install over. Confirm that first.".into());
        }
    }
    let token = answers.token.trim();
    if !token.is_empty() && (token.len() < 20 || token.contains(char::is_whitespace)) {
        return Err("That doesn't look like a Cloudflare API token. Copy the whole token from Cloudflare.".into());
    }
    let email = answers.email.trim();
    if !email.is_empty() && !(email.contains('@') && email.rsplit('@').next().is_some_and(|d| d.contains('.')) && !email.contains(char::is_whitespace)) {
        return Err("That email doesn't look right. Leave it empty for no alerts.".into());
    }
    Ok(())
}

const HTML: &str = include_str!("page.html");

#[cfg(test)]
mod tests {
    use super::*;
    use crate::install::problem::Problem;

    #[test]
    fn events_become_what_the_page_draws() {
        let failed = event_json(&Event::Failed(Problem {
            step: "Start the router".into(),
            action: "setting it up".into(),
            said: "boom".into(),
            cause: "c".into(),
            fix: "f".into(),
            link: None,
        }));
        assert_eq!(failed["kind"], "failed");
        assert_eq!(failed["step"], "Start the router");
        let plan = event_json(&Event::Plan(vec![("router", "The router")]));
        assert!(plan["steps"][0]["about"].as_str().is_some_and(|a| a.contains("visit")));
        assert!(plan["steps"][0]["est"].as_u64().is_some_and(|s| s > 0));
        let note = event_json(&Event::Note { step: Some("protection"), text: "a line".into() });
        assert_eq!((note["kind"].as_str(), note["step"].as_str()), (Some("note"), Some("protection")));
        let finished = event_json(&Event::Finished { id: "bucket", skipped: true, secs: 0 });
        assert_eq!((finished["id"].as_str(), finished["skipped"].as_bool()), (Some("bucket"), Some(true)));
    }

    #[test]
    fn a_started_install_moves_only_when_the_person_says_so() {
        let questions = Questions { region: "us-east-1".into(), domain: "example.com".into(), started: true, ..Default::default() };
        let answers = |region: &str, domain: &str, start_over: bool| Answers { region: region.into(), domain: domain.into(), email: String::new(), token: String::new(), start_over };
        assert!(!answers("us-east-1", "Example.com.", false).moves(&questions));
        assert!(check_answers(&answers("us-east-1", "example.com", false), &questions).is_ok());
        assert!(answers("us-west-2", "example.com", false).moves(&questions));
        assert!(check_answers(&answers("us-west-2", "example.com", false), &questions).is_err());
        assert!(check_answers(&answers("us-east-1", "other.com", true), &questions).is_ok());
        // A finished install keeps both, whatever the page sends.
        let finished = Questions { fixed: true, ..questions.clone() };
        assert!(!answers("us-west-2", "other.com", false).moves(&finished));
        // Only a bucket so far: no domain to change.
        let bucket = Questions { domain: String::new(), ..questions };
        assert!(!answers("us-east-1", "new.com", false).moves(&bucket));
        let short = Answers { token: "abc".into(), ..answers("us-east-1", "example.com", false) };
        assert!(check_answers(&short, &bucket).is_err());
    }

    #[test]
    fn the_page_never_puts_text_in_unescaped() {
        // Every value from an event goes through esc() before it reaches innerHTML.
        for line in HTML.lines().filter(|l| l.contains("e.") && l.contains("innerHTML")) {
            assert!(!line.contains("+ e."), "{line}");
        }
        // The same for what a server and `ssh` say.
        for line in HTML.lines().skip_while(|l| !l.starts_with("function askedHtml")).take_while(|l| !l.starts_with("document.addEventListener")) {
            for said in ["a.question", "p.what", "p.fix", "p.said", "c.name", "c.detail", "c.fix", "p.title", "p.about", "r.link", "r.home", "r.open", "s.server", "place +", "has.version", "has.domain +"] {
                assert!(!line.contains(&format!("+ {said}")) && !line.contains(&format!("({said} +")), "{line}");
            }
        }
    }

    /// One request to a page, as its own script or a helper sends it: the status, and what came back.
    fn sent(page: &Page, method: &str, path: &str, header: (&str, &str), body: &str) -> (u16, String) {
        use std::io::{Read as _, Write as _};
        let mut stream = std::net::TcpStream::connect(&page.asker.at).unwrap();
        write!(stream, "{method} {path} HTTP/1.1\r\nhost: page\r\n{}: {}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", header.0, header.1, body.len()).unwrap();
        let mut said = String::new();
        stream.read_to_string(&mut said).unwrap();
        let (head, body) = said.split_once("\r\n\r\n").unwrap();
        (head[9..12].parse().unwrap(), body.to_owned())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_place_is_picked_and_can_be_left_until_something_changes() {
        let page = Page::serve().await.unwrap();
        let key = page.url.split_once("k=").unwrap().1.to_owned();
        let post = |path: &str, body: &str| tokio::task::block_in_place(|| sent(&page, "POST", path, ("x-forkrail-key", &key), body)).0;
        let state = || serde_json::from_str::<Value>(&tokio::task::block_in_place(|| sent(&page, "GET", "/state", ("x-forkrail-key", &key), "")).1).unwrap();
        // One that's given isn't asked for.
        assert_eq!(page.place(Some(Place::Aws)).await, Some(Place::Aws));
        assert_eq!((state()["choosing"].as_bool(), state()["place"].as_str()), (Some(false), Some("aws")));
        let asking = tokio::spawn({
            let page = page.clone();
            async move { page.place(None).await }
        });
        while state()["choosing"] != true {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(post("/place", r#"{"place":"moon"}"#), 400);
        assert_eq!(tokio::task::block_in_place(|| sent(&page, "POST", "/place", ("x-forkrail-key", "guessed"), r#"{"place":"server"}"#)).0, 404);
        assert_eq!(post("/place", r#"{"place":"server"}"#), 200);
        assert_eq!(asking.await.unwrap(), Some(Place::Server));
        assert_eq!(post("/place", r#"{"place":"aws"}"#), 400, "it's picked already");

        // What the person does there reaches whoever sets it up.
        assert_eq!(post("/server", r#"{"do":"check"}"#), 400, "nobody listens yet");
        let mut commands = page.commands();
        assert_eq!(post("/server", r#"{"do":"connect","address":"203.0.113.7","user":"root","port":""}"#), 200);
        assert_eq!(commands.recv().await, Some(Command::Connect { address: "203.0.113.7".into(), user: "root".into(), port: String::new(), here: false }));
        assert_eq!(post("/server", r#"{"do":"format"}"#), 400);
        assert_eq!(post("/server", r#"{"do":"install","domain":"https://example.com/"}"#), 400);
        assert_eq!(post("/server", r#"{"do":"install","domain":" Apps.Example.com."}"#), 200);
        assert_eq!(commands.recv().await, Some(Command::Install { domain: "apps.example.com".into() }));

        assert_eq!(state()["may_leave"], true);
        assert_eq!(post("/place", r#"{"place":null}"#), 200);
        page.left().await;
        assert_eq!(page.place(Some(Place::Server)).await, Some(Place::Server));
        page.stay();
        assert_eq!(post("/place", r#"{"place":null}"#), 400);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn what_ssh_asks_is_answered_on_the_page() {
        let page = Page::serve().await.unwrap();
        let key = page.url.split_once("k=").unwrap().1.to_owned();
        let asks = |key: String, question: &'static str| {
            let page = page.clone();
            tokio::task::spawn_blocking(move || sent(&page, "POST", askpass::PATH, (askpass::KEY_HEADER, &key), question))
        };
        let asked = || serde_json::from_str::<Value>(&tokio::task::block_in_place(|| sent(&page, "GET", "/state", ("x-forkrail-key", &key), "")).1).unwrap()["asked"].clone();
        // Neither key does the other's work.
        assert_eq!(asks(key.clone(), "a password?").await.unwrap().0, 404);
        assert_eq!(tokio::task::block_in_place(|| sent(&page, "GET", "/state", ("x-forkrail-key", &page.asker.key), "")).0, 404);

        for (answer, want) in [(json!("pass\"word ü"), (200, "pass\"word ü")), (Value::Null, (410, ""))] {
            let waiting = asks(page.asker.key.clone(), "root@203.0.113.7's password: ");
            while asked().is_null() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            assert_eq!(asked()["question"], "root@203.0.113.7's password: ");
            let given = json!({"id": asked()["id"], "answer": answer}).to_string();
            assert_eq!(tokio::task::block_in_place(|| sent(&page, "POST", "/answer", ("x-forkrail-key", &key), &given)).0, 200);
            let (status, said) = waiting.await.unwrap();
            assert_eq!(status, want.0);
            if status == 200 {
                assert_eq!(said, want.1);
            }
            assert!(asked().is_null(), "it's answered, so it's gone");
        }

        // One that got in answers for itself, until the next server.
        let password = "root@203.0.113.7's password: ";
        let (waiting, next) = (asks(page.asker.key.clone(), password), async {
            while asked().is_null() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            json!({"id": asked()["id"], "answer": "right"}).to_string()
        });
        let given = next.await;
        tokio::task::block_in_place(|| sent(&page, "POST", "/answer", ("x-forkrail-key", &key), &given));
        assert_eq!(waiting.await.unwrap(), (200, "right".into()));
        page.keep_answers();
        assert_eq!(asks(page.asker.key.clone(), password).await.unwrap(), (200, "right".into()));
        page.forget_answers();
        let waiting = asks(page.asker.key.clone(), password);
        while asked().is_null() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        page.unask();
        assert_eq!(waiting.await.unwrap().0, 410);
    }
}
