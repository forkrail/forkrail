//! The router's own log as rows of the log store, on a server where nothing else reads it
//! (`FORKRAIL_LOG_ROWS=1`): what Vector makes of the router's files on AWS
//! (deploy/aws/vector/vector.yaml), made at once and sent with the apps' lines (`sink.rs`).
//!
//! Requests, invocations and web events are rows of their own tables and nowhere else: a journal
//! with every request in it would cost more than the requests. Everything else is a row of
//! `router_events`, and is printed.

use std::fmt::{Debug, Write as _};
use std::io::Write as _;
use std::sync::Arc;

use tracing::field::{Field, Visit};
use tracing::{Event, Metadata, Subscriber};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::{Context, Filter, Layer};

use crate::sink::{self, Sink, Table};

/// A worker's life in five lines; the `invocation` line has all of it.
const PART_OF_INVOCATION: [&str; 5] = ["spawning worker", "worker connected", "retiring worker", "worker disconnected", "worker ended"];

/// The table a message's fields are the columns of.
fn table(message: &str) -> Option<Table> {
    Some(match message {
        "request" => Table::Requests,
        "invocation" => Table::Invocations,
        "web event" => Table::WebEvents,
        _ => return None,
    })
}

/// Only what an event says, not its fields.
#[derive(Default)]
struct Message(String);

impl Visit for Message {
    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        if field.name() == "message" {
            let _ = write!(self.0, "{value:?}");
        }
    }
}

/// The events that aren't rows of a table of their own, for what's printed.
pub struct Printed(EnvFilter);

impl Printed {
    pub fn new(level: EnvFilter) -> Self {
        Printed(level)
    }
}

impl<S: Subscriber> Filter<S> for Printed {
    fn enabled(&self, meta: &Metadata<'_>, cx: &Context<'_, S>) -> bool {
        Filter::enabled(&self.0, meta, cx)
    }

    fn event_enabled(&self, event: &Event<'_>, _: &Context<'_, S>) -> bool {
        let mut said = Message::default();
        event.record(&mut said);
        table(&said.0).is_none()
    }
}

/// An event's fields as JSON, each with a comma after it.
#[derive(Default)]
struct Fields {
    json: Vec<u8>,
    message: String,
    /// Those that `router_events` has columns for.
    named: Vec<u8>,
    /// Texts that are JSON themselves, for a map's column.
    maps: bool,
}

impl Fields {
    fn name(&mut self, field: &Field) -> &mut Vec<u8> {
        let to = if matches!(field.name(), "worker" | "deployment" | "request") { &mut self.named } else { &mut self.json };
        let _ = write!(to, "\"{}\":", field.name());
        to
    }

    fn number(&mut self, field: &Field, value: impl std::fmt::Display) {
        let _ = write!(self.name(field), "{value},");
    }
}

impl Visit for Fields {
    fn record_str(&mut self, field: &Field, value: &str) {
        let map = self.maps && matches!(field.name(), "properties" | "flags");
        let to = self.name(field);
        match map {
            true => to.extend_from_slice(value.as_bytes()),
            false => sink::push_json(to, value),
        }
        to.push(b',');
    }

    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        if field.name() == "message" {
            let _ = write!(self.message, "{value:?}");
        } else {
            self.record_str(field, &format!("{value:?}"));
        }
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.number(field, value);
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.number(field, value);
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.number(field, value);
    }

    fn record_f64(&mut self, field: &Field, value: f64) {
        // JSON has no word for the others.
        if value.is_finite() {
            self.number(field, value);
        }
    }
}

/// Makes every event a row of the sink it finds.
pub struct Rows(pub fn() -> Option<&'static Arc<Sink>>);

impl<S: Subscriber> Layer<S> for Rows {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        // Events from before the sink is there are only printed.
        let Some(sink) = (self.0)() else { return };
        let mut said = Message::default();
        event.record(&mut said);
        if PART_OF_INVOCATION.contains(&said.0.as_str()) {
            return;
        }
        let of = table(&said.0);
        let mut fields = Fields { json: Vec::with_capacity(1024), maps: of == Some(Table::WebEvents), ..Fields::default() };
        event.record(&mut fields);
        let Fields { mut json, message, named, .. } = fields;
        if let Some(table) = of {
            return sink.log_row(table, &[&named, &json]);
        }
        json.pop();
        let mut row = named;
        let mut text = |name: &str, value: &str| {
            let _ = write!(row, "\"{name}\":");
            sink::push_json(&mut row, value);
            row.push(b',');
        };
        text("level", event.metadata().level().as_str());
        text("target", event.metadata().target());
        text("message", &message);
        text("fields", &format!("{{{}}}", String::from_utf8_lossy(&json)));
        sink.log_row(Table::RouterEvents, &[&row]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{LazyLock, Mutex};
    use tracing::{info, warn};
    use tracing_subscriber::prelude::*;

    #[test]
    fn a_line_is_a_row_of_its_table_or_an_event() {
        static SINK: LazyLock<Arc<Sink>> = LazyLock::new(|| Arc::new(sink::tests::sink()));
        let printed = Arc::new(Mutex::new(Vec::new()));
        #[derive(Clone)]
        struct To(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for To {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let to = To(printed.clone());
        let print = tracing_subscriber::fmt::layer().with_ansi(false).with_writer(move || to.clone());
        let layers = tracing_subscriber::registry().with(Rows(|| Some(&SINK))).with(print.with_filter(Printed::new(EnvFilter::new("info"))));
        tracing::subscriber::with_default(layers, || {
            let (none, path): (Option<&str>, _) = (None, "/a\"b");
            info!(request = "r1", project = "shop", path = %path, query = none, status = 200u16, latitude = Some(1.5f64), odd = f64::NAN, "request");
            info!(worker = "w1", hedge = true, "invocation");
            info!(properties = Some("{\"plan\":\"pro\"}"), flags = none, visitor = u64::MAX, "web event");
            info!(worker = "w1", "worker ended");
            warn!(worker = "w1", error = %"no \"room\"", left = -3i64, "a disk is full");
        });
        let rows = |table| sink::tests::rows(&SINK, table);
        let requests = rows(Table::Requests);
        assert_eq!(requests.len(), 1, "{requests:?}");
        assert_eq!((requests[0]["path"].as_str(), requests[0]["status"].as_u64(), requests[0]["request"].as_str(), requests[0]["latitude"].as_f64()), (Some(path()), Some(200), Some("r1"), Some(1.5)));
        assert!(requests[0].get("query").is_none() && requests[0].get("odd").is_none() && requests[0].get("message").is_none() && requests[0]["router"].is_string() && requests[0]["time"].is_number());
        assert_eq!(rows(Table::Invocations)[0]["hedge"], true);
        let web = rows(Table::WebEvents);
        assert_eq!((&web[0]["properties"]["plan"], web[0]["visitor"].as_u64()), (&serde_json::json!("pro"), Some(u64::MAX)));
        let events = rows(Table::RouterEvents);
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!((events[0]["level"].as_str(), events[0]["message"].as_str(), events[0]["worker"].as_str()), (Some("WARN"), Some("a disk is full"), Some("w1")));
        assert_eq!(serde_json::from_str::<serde_json::Value>(events[0]["fields"].as_str().unwrap()).unwrap(), serde_json::json!({"error": "no \"room\"", "left": -3}));
        let printed = String::from_utf8(printed.lock().unwrap().clone()).unwrap();
        assert!(printed.contains("a disk is full") && printed.contains("worker ended") && !printed.contains("web event") && !printed.contains("invocation"), "{printed}");
    }

    fn path() -> &'static str {
        "/a\"b"
    }
}
