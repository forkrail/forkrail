//! ClickHouse's HTTP protocol, as far as it's used: `/ping`, a query as the body, rows after a
//! `query=INSERT INTO t FORMAT JSONEachRow`.

use crate::plan::{self, Ctx};
use crate::print::{Format, print};
use crate::sql::{Parser, parse};
use crate::store::{Limits, Refused, Store, now};
use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Incoming;
use hyper::header::{ACCEPT_ENCODING, AUTHORIZATION, CONTENT_ENCODING, CONTENT_TYPE, HeaderMap, WWW_AUTHENTICATE};
use hyper::{Method, Request, Response, StatusCode};
use std::collections::HashMap;
use std::convert::Infallible;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::Semaphore;
use tracing::warn;

/// Queries at once: each reads files and holds groups, and pages ask a dozen together.
const AT_ONCE: usize = 2;
/// Rows of one batch, also as they were before gzip.
const MAX_BODY: usize = 64 << 20;
const LONGEST: Duration = Duration::from_secs(30);

/// Someone who may ask, and what: read everything, write everything, write one table.
#[derive(Clone, Debug)]
pub struct User {
    pub name: String,
    pub password: String,
    pub reads: bool,
    pub writes: Writes,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Writes {
    Nothing,
    One(String),
    All,
}

#[derive(Clone, Debug)]
pub struct Config {
    pub dir: PathBuf,
    pub users: Vec<User>,
    pub limits: Limits,
}

/// The log store, open and looked after.
pub struct Logs {
    store: Arc<Store>,
    users: Vec<User>,
    asking: Semaphore,
}

type Answer = Response<Full<Bytes>>;

impl Logs {
    /// Open the store and start looking after it: rows to disk, old ones out.
    pub fn open(config: Config) -> Result<Arc<Logs>, String> {
        let schema = crate::schema::read(crate::SCHEMA)?;
        let store = Arc::new(Store::open(&config.dir, schema, config.limits)?);
        let kept = Arc::downgrade(&store);
        std::thread::Builder::new()
            .name("logs".into())
            .spawn(move || {
                while let Some(store) = kept.upgrade() {
                    let more = store.tend();
                    drop(store);
                    std::thread::sleep(Duration::from_secs(if more { 1 } else { 10 }));
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(Arc::new(Logs { store, users: config.users, asking: Semaphore::new(AT_ONCE) }))
    }

    /// What's in memory, to disk: for a stop.
    pub fn close(&self) {
        if let Err(e) = self.store.flush() {
            warn!(error = %e, "the last rows stay in the file they arrived in");
        }
    }

    /// Rows from this same process.
    pub fn insert(&self, table: &str, rows: &[u8]) -> Result<u64, String> {
        self.store.insert(table, rows).map_err(|(Refused::Rows(e) | Refused::Later(e))| e)
    }

    /// Serve one connection.
    pub async fn serve(self: Arc<Self>, io: impl AsyncRead + AsyncWrite + Unpin + Send + 'static) {
        let service = hyper::service::service_fn(move |request| {
            let logs = self.clone();
            async move { Ok::<_, Infallible>(logs.answer(request).await) }
        });
        let _ = hyper::server::conn::http1::Builder::new()
            .timer(hyper_util::rt::TokioTimer::new())
            .header_read_timeout(Duration::from_secs(75))
            .serve_connection(hyper_util::rt::TokioIo::new(io), service)
            .await;
    }

    fn user(&self, headers: &HeaderMap) -> Option<User> {
        let text = |name: &str| headers.get(name).and_then(|v| v.to_str().ok()).map(str::to_owned);
        let (name, password) = match (text("x-clickhouse-user"), text("x-clickhouse-key")) {
            (Some(user), Some(key)) => (user, key),
            _ => {
                use base64::Engine;
                let basic = headers.get(AUTHORIZATION)?.to_str().ok()?.strip_prefix("Basic ")?.to_owned();
                let both = String::from_utf8(base64::engine::general_purpose::STANDARD.decode(basic).ok()?).ok()?;
                let (user, key) = both.split_once(':')?;
                (user.to_owned(), key.to_owned())
            }
        };
        // Every user is compared, each in the same time whatever is sent.
        let mut found = None;
        for u in &self.users {
            let same = u.password.len() == password.len() && u.password.bytes().zip(password.bytes()).fold(0, |d, (a, b)| d | (a ^ b)) == 0;
            if same && u.name == name && !u.password.is_empty() {
                found = Some(u.clone());
            }
        }
        found
    }

    async fn answer(self: Arc<Self>, request: Request<Incoming>) -> Answer {
        if request.method() == Method::GET && matches!(request.uri().path(), "/ping" | "/replicas_status") {
            return text(StatusCode::OK, "Ok.\n");
        }
        let Some(user) = self.user(request.headers()) else {
            let mut no = text(StatusCode::UNAUTHORIZED, "Code: 516. DB::Exception: Authentication failed: password is incorrect, or there is no user with such name. (AUTHENTICATION_FAILED)\n");
            no.headers_mut().insert(WWW_AUTHENTICATE, "Basic realm=\"logs\"".parse().expect("a header"));
            return no;
        };
        let asked: HashMap<String, String> = request.uri().query().map(pairs).unwrap_or_default();
        let gzip_in = request.headers().get(CONTENT_ENCODING).is_some_and(|e| e == "gzip");
        let gzip_out = request.headers().get(ACCEPT_ENCODING).and_then(|e| e.to_str().ok()).is_some_and(|e| e.contains("gzip"));
        let body = match Limited::new(request.into_body(), MAX_BODY).collect().await {
            Ok(body) => body.to_bytes(),
            Err(e) => return text(StatusCode::PAYLOAD_TOO_LARGE, &format!("Code: 210. DB::Exception: the request's body: {e}\n")),
        };
        if let Some((table, format)) = asked.get("query").and_then(|q| insert_into(q)) {
            if user.writes != Writes::All && user.writes != Writes::One(table.clone()) {
                return refused(&user, "write there");
            }
            if format != "JSONEachRow" {
                return text(StatusCode::BAD_REQUEST, "Code: 73. DB::Exception: rows come as JSONEachRow here\n");
            }
            let took = tokio::task::spawn_blocking(move || {
                let body = if gzip_in { unzip(&body).map_err(Refused::Rows)? } else { body };
                self.store.insert(&table, &body)
            });
            return match took.await {
                Ok(Ok(_)) => text(StatusCode::OK, ""),
                Ok(Err(Refused::Rows(e))) if e.contains("does not exist") => text(StatusCode::NOT_FOUND, &format!("Code: 60. DB::Exception: {e}. (UNKNOWN_TABLE)\n")),
                Ok(Err(Refused::Rows(e))) => text(StatusCode::BAD_REQUEST, &format!("Code: 27. DB::Exception: {e}. (CANNOT_PARSE_INPUT_ASSERTION_FAILED)\n")),
                Ok(Err(Refused::Later(e))) => text(StatusCode::INTERNAL_SERVER_ERROR, &format!("Code: 243. DB::Exception: {e}\n")),
                Err(e) => text(StatusCode::INTERNAL_SERVER_ERROR, &format!("Code: 49. DB::Exception: {e}\n")),
            };
        }
        if !user.reads {
            return refused(&user, "read");
        }
        let Ok(asking) = self.asking.acquire().await else { return text(StatusCode::SERVICE_UNAVAILABLE, "stopping\n") };
        let logs = self.clone();
        let asks = tokio::task::spawn_blocking(move || {
            let body = if gzip_in { unzip(&body)? } else { body };
            let mut sql = asked.get("query").cloned().unwrap_or_default();
            if !sql.is_empty() && !body.is_empty() {
                sql.push('\n');
            }
            sql.push_str(std::str::from_utf8(&body).map_err(|_| "a query is text")?);
            let format = asked.get("default_format").map(String::as_str);
            logs.ask(&sql, format, &asked).and_then(|(out, format)| match gzip_out && out.len() > 1024 {
                true => Ok((zip(&out)?, format, true)),
                false => Ok((out, format, false)),
            })
        })
        .await;
        drop(asking);
        match asks {
            Ok(Ok((out, format, gzip))) => {
                let kind = if format == Format::Json { "application/x-ndjson; charset=UTF-8" } else { "text/tab-separated-values; charset=UTF-8" };
                let mut yes = Response::new(Full::new(Bytes::from(out)));
                yes.headers_mut().insert(CONTENT_TYPE, kind.parse().expect("a header"));
                if gzip {
                    yes.headers_mut().insert(CONTENT_ENCODING, "gzip".parse().expect("a header"));
                }
                yes
            }
            Ok(Err(e)) => text(StatusCode::BAD_REQUEST, &format!("Code: 62. DB::Exception: {e}\n")),
            Err(e) => {
                warn!(error = %e, "a query about logs failed");
                text(StatusCode::INTERNAL_SERVER_ERROR, "Code: 49. DB::Exception: the query failed; this server's journal says why\n")
            }
        }
    }

    /// A query's answer, in the format it names or `format`.
    pub fn ask(&self, sql: &str, format: Option<&str>, asked: &HashMap<String, String>) -> Result<(Vec<u8>, Format), String> {
        let (query, named) = parse(sql)?;
        let name = named.as_deref().or(format).unwrap_or("TabSeparated");
        let format = Format::named(name).ok_or_else(|| format!("the format {name} isn't here"))?;
        let params: HashMap<String, String> = asked.iter().filter_map(|(k, v)| Some((k.strip_prefix("param_")?.to_owned(), v.clone()))).collect();
        let longest = asked.get("max_execution_time").and_then(|s| s.parse().ok()).filter(|s| *s > 0).map_or(LONGEST, |s| Duration::from_secs(s).min(LONGEST));
        let ctx = Ctx { tables: &*self.store, params: &params, now: now(), until: Instant::now() + longest };
        Ok((print(&plan::run(&ctx, &query, &[])?, format), format))
    }
}

/// `INSERT INTO [db.]table [(columns)] FORMAT name`: the table and the format.
fn insert_into(sql: &str) -> Option<(String, String)> {
    let mut p = Parser::new(sql).ok()?;
    if !p.eat("INSERT") {
        return None;
    }
    p.need("INTO").ok()?;
    let (_, table) = p.table().ok()?;
    p.need("FORMAT").ok()?;
    let format = p.name().ok()?;
    p.at_end().then_some((table, format))
}

fn refused(user: &User, what: &str) -> Answer {
    text(StatusCode::FORBIDDEN, &format!("Code: 497. DB::Exception: {}: Not enough privileges: may not {what}. (ACCESS_DENIED)\n", user.name))
}

fn text(status: StatusCode, body: &str) -> Answer {
    let mut r = Response::new(Full::new(Bytes::from(body.to_owned())));
    *r.status_mut() = status;
    r.headers_mut().insert(CONTENT_TYPE, "text/plain; charset=UTF-8".parse().expect("a header"));
    r
}

fn pairs(query: &str) -> HashMap<String, String> {
    let plain = |s: &str| {
        let (mut out, mut from) = (Vec::with_capacity(s.len()), s.as_bytes());
        while let Some((b, rest)) = from.split_first() {
            from = rest;
            out.push(match b {
                b'+' => b' ',
                b'%' => match from.get(..2).and_then(|h| std::str::from_utf8(h).ok()).and_then(|h| u8::from_str_radix(h, 16).ok()) {
                    Some(v) => {
                        from = &from[2..];
                        v
                    }
                    None => b'%',
                },
                b => *b,
            });
        }
        String::from_utf8_lossy(&out).into_owned()
    };
    query.split('&').filter(|p| !p.is_empty()).map(|p| p.split_once('=').map_or_else(|| (plain(p), String::new()), |(k, v)| (plain(k), plain(v)))).collect()
}

fn unzip(body: &[u8]) -> Result<Bytes, String> {
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(body).take(MAX_BODY as u64 + 1).read_to_end(&mut out).map_err(|e| format!("the request's gzip: {e}"))?;
    if out.len() > MAX_BODY { Err("the request's body is too large".into()) } else { Ok(out.into()) }
}

fn zip(out: &[u8]) -> Result<Vec<u8>, String> {
    let mut z = flate2::write::GzEncoder::new(Vec::with_capacity(out.len() / 5), flate2::Compression::fast());
    z.write_all(out).and_then(|()| z.finish()).map_err(|e| e.to_string())
}
