//! Fields a newer forkrail wrote into a stored record that this one doesn't know. A record is read,
//! changed and written back whole (settings, a project, the routing table), so without these an
//! older CLI or function would drop what a newer one added each time it wrote: a feature's
//! settings would vanish after an upgrade went back, or when someone used an older CLI. They're
//! read into [`Unknown`] and written back as they were.

use std::hash::{Hash, Hasher};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// A record's fields this build doesn't know, kept as they were. Put it in a record as
/// `#[serde(flatten)] pub unknown: Unknown`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Unknown(pub Map<String, Value>);

impl Unknown {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl Hash for Unknown {
    fn hash<H: Hasher>(&self, state: &mut H) {
        serde_json::to_string(&self.0).unwrap_or_default().hash(state);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Default, Serialize, Deserialize, PartialEq)]
    struct Record {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        memory: Option<u32>,
        #[serde(flatten)]
        unknown: Unknown,
    }

    #[test]
    fn what_a_newer_build_wrote_is_written_back() {
        let newer = r#"{"name":"web","memory":512,"queues":{"jobs":{"batch":10}},"edge":true}"#;
        let mut record: Record = serde_json::from_str(newer).unwrap();
        assert_eq!(record.unknown.0.len(), 2);
        record.memory = Some(1024);
        let written: Value = serde_json::to_value(&record).unwrap();
        assert_eq!(written["queues"]["jobs"]["batch"], 10);
        assert_eq!(written["edge"], true);
        assert_eq!(written["memory"], 1024);
        // A record with nothing unknown writes nothing more.
        let plain = Record { name: "a".into(), ..Default::default() };
        assert_eq!(serde_json::to_string(&plain).unwrap(), r#"{"name":"a"}"#);
    }
}
