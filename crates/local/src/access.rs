//! Who may ask what. Each part of forkrail has its own key pair, in a file only it and the store
//! can read, and may do what its AWS role lets it (deploy/install's templates: install-roles.yaml,
//! queues.yaml, state.yaml), told by service, operation and name. The router faces the internet and
//! the dashboard is an app like any other, so neither can read a project's secrets, or change what
//! is served.

use std::collections::HashMap;

use forkrail_common::files::TOKEN_KEY_PARAM;
use forkrail_common::install::{CHALLENGE_KEY_PARAM, CLICKHOUSE_BUILDLOG_PARAM, CLICKHOUSE_READER_PARAM, CLOUDFLARE_TOKEN_PARAM, CLOUDFRONT_SECRET_PARAM, CLOUD_KEY_PARAM, EVENTS_QUEUE, GITHUB_APP_PARAM, PEER_KEY_PARAM, ROUTES_KEY, SPEND_QUEUE, STATE_TABLE, WEB_TABLE};
use forkrail_common::{codecache, queue, schedules};
use hyper::Method;
use serde_json::Value;

/// A part of forkrail that asks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Part {
    /// Deploys, settings, secrets: everything here.
    Control,
    /// Reads what it serves, and writes caches, logs and counts.
    Router,
    /// The web pages: reads deployments, keeps people and their sessions, asks control.
    Dashboard,
    /// The CLI's tests, and nothing on a server.
    #[doc(hidden)]
    Test,
}

/// What's done with an object. Listing one bucket's names is `List`, of a prefix.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Does {
    Get,
    Put,
    Delete,
    List,
}

impl Part {
    /// S3: an object, or a prefix that's listed.
    pub(crate) fn may_object(self, does: Does, bucket: &str, key: &str) -> bool {
        let under = |prefixes: &[&str]| prefixes.iter().any(|p| key.starts_with(p));
        let ours = bucket.starts_with("forkrail-artifacts-");
        match self {
            Self::Control | Self::Test => true,
            // The bodies of messages too big for a queue.
            Self::Router if bucket.starts_with("forkrail-queue-") => matches!(does, Does::Get | Does::Put) && key.starts_with("queue/"),
            Self::Router if !ours => false,
            Self::Router => match does {
                Does::Get => key == ROUTES_KEY || under(&["static/", "images/", "files/", "state/certs/", "state/acme/", "state/spend/", "state/routers/", "state/insights/"]),
                Does::Put => under(&["images/", "files/", "state/certs/", "state/acme/", "state/spend/", "state/routers/", "state/insights/salts/"]),
                Does::Delete => under(&["images/files.", "files/", "state/acme/", "state/insights/salts/"]),
                Does::List => true,
            },
            // Not the certificates' keys, nor the account they're made with.
            Self::Dashboard => match does {
                Does::Get if key.starts_with("state/certs/") => ours && !key.ends_with("/key.pem") && !key.ends_with("/account.json"),
                Does::Get => ours && under(&["state/", "logs/builds/", "previews/", "static/manifests/"]),
                Does::Put => ours && key.starts_with("previews/"),
                Does::Delete => false,
                Does::List => ours,
            },
        }
    }

    /// A service whose requests are JSON: DynamoDB, SSM, KMS, SQS.
    pub(crate) fn may_ask(self, service: &str, operation: &str, input: &Value) -> bool {
        if matches!(self, Self::Control | Self::Test) {
            return true;
        }
        let text = |name: &str| input[name].as_str().unwrap_or_default();
        match service {
            "dynamodb" => tables(operation, input).is_some_and(|tables| tables.iter().all(|table| self.may_table(operation, table))),
            // One by its name: a list of them would have others in it.
            "ssm" => operation == "GetParameter" && self.may_read(text("Name")),
            "kms" => {
                let bound = input["EncryptionContext"]["forkrail"].as_str().unwrap_or_default();
                match self {
                    Self::Router => operation == "Decrypt" && bound == "drain-secret",
                    _ => operation == "DescribeKey" || operation == "Encrypt" && text("KeyId").ends_with("alias/forkrail-notify") && matches!(bound, "smtp-password" | "webhook-secret"),
                }
            }
            "sqs" => {
                let to = text("QueueUrl").trim_end_matches('/').rsplit('/').next().unwrap_or_default();
                self == Self::Router
                    && match operation {
                        "SendMessage" => [queue::LINE, EVENTS_QUEUE, SPEND_QUEUE, codecache::QUEUE].contains(&to),
                        "ReceiveMessage" | "DeleteMessage" | "DeleteMessageBatch" | "ChangeMessageVisibility" | "GetQueueAttributes" => [queue::LINE, schedules::QUEUE].contains(&to),
                        _ => false,
                    }
            }
            _ => false,
        }
    }

    fn may_table(self, operation: &str, table: &str) -> bool {
        let reads = matches!(operation, "GetItem" | "BatchGetItem" | "Query" | "DescribeTable");
        let writes = matches!(operation, "PutItem" | "UpdateItem" | "DeleteItem" | "BatchWriteItem" | "TransactWriteItems");
        match self {
            Self::Control | Self::Test => true,
            Self::Router => table == queue::LINE && operation == "PutItem" || table == queue::WORKFLOW_TABLE && (reads || writes),
            Self::Dashboard => table == STATE_TABLE && reads || table == WEB_TABLE && (reads || writes),
        }
    }

    /// Whether a parameter may be read, opened if it's a secret.
    fn may_read(self, name: &str) -> bool {
        match self {
            Self::Control | Self::Test => true,
            Self::Router => [CLOUDFLARE_TOKEN_PARAM, CHALLENGE_KEY_PARAM, PEER_KEY_PARAM, CLOUDFRONT_SECRET_PARAM, CLOUD_KEY_PARAM, TOKEN_KEY_PARAM].contains(&name),
            Self::Dashboard => [CLICKHOUSE_READER_PARAM, CLICKHOUSE_BUILDLOG_PARAM, GITHUB_APP_PARAM].contains(&name) || name.starts_with("/forkrail/web/"),
        }
    }

    /// Lambda, by a request's method and address. Which of the server's own functions a part may
    /// call is theirs to say (`Functions::invoke`).
    pub(crate) fn may_function(self, method: &Method, path: &[&str]) -> bool {
        match (self, method, path.get(1..).unwrap_or_default()) {
            (Self::Control | Self::Test, ..) => true,
            (_, &Method::POST, ["functions", _, "invocations"]) => true,
            // An app's settings have its secrets in them: the router starts the app with those, and
            // the dashboard is refused them.
            (Self::Router, &Method::GET, ["functions", _, "configuration"]) => true,
            (Self::Dashboard, &Method::GET, ["functions", name, "configuration"]) => {
                let name = name.rsplit(':').next().unwrap_or_default();
                name.starts_with("forkrail-") && !name.starts_with("forkrail-app-")
            }
            _ => false,
        }
    }

    /// Scheduler: the router puts off the queues' messages, and control does the rest.
    pub(crate) fn may_schedule(self, method: &Method, path: &str, input: &Value) -> bool {
        match self {
            Self::Control | Self::Test => true,
            Self::Router => method == Method::POST && path.starts_with("/schedules/") && input["GroupName"] == queue::LINE,
            Self::Dashboard => false,
        }
    }
}

/// The tables a request is about. None when it doesn't say.
fn tables<'a>(operation: &str, input: &'a Value) -> Option<Vec<&'a str>> {
    let tables: Vec<&str> = match operation {
        "BatchGetItem" | "BatchWriteItem" => input["RequestItems"].as_object()?.keys().map(String::as_str).collect(),
        "TransactWriteItems" => input["TransactItems"].as_array()?.iter().map(|item| item.as_object()?.values().find(|write| !write.is_null())?["TableName"].as_str()).collect::<Option<_>>()?,
        _ => vec![input["TableName"].as_str()?],
    };
    // An ARN ends with the table's name (`Table::load`).
    Some(tables.into_iter().map(|t| t.rsplit_once(":table/").map_or(t, |(_, name)| name)).collect())
}

/// The key pairs, by their public half.
#[derive(Default)]
pub struct Access {
    keys: HashMap<String, (String, Part)>,
}

impl Access {
    pub fn new(keys: impl IntoIterator<Item = (Part, String, String)>) -> Self {
        Self { keys: keys.into_iter().map(|(part, id, secret)| (id, (secret, part))).collect() }
    }

    pub(crate) fn key(&self, id: &str) -> Option<&(String, Part)> {
        self.keys.get(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const BUCKET: &str = "forkrail-artifacts-000000000000";

    fn may(part: Part, does: Does, key: &str) -> bool {
        part.may_object(does, BUCKET, key)
    }

    #[test]
    fn the_router_serves_and_changes_nothing_that_is_served() {
        let router = Part::Router;
        for key in ["state/routes.json", "static/manifests/ab.json", "files/st_1/a.png", "state/certs/a.com/key.pem"] {
            assert!(may(router, Does::Get, key), "{key}");
        }
        for key in ["state/settings.json", "state/projects/shop.json", "state/deployments/ab.json", "deployments/ab.zip", "logs/builds/ab.log"] {
            assert!(!may(router, Does::Get, key), "{key}");
        }
        assert!(may(router, Does::Put, "state/certs/a.com/key.pem") && may(router, Does::Put, "images/shop/ab"));
        for key in ["state/routes.json", "static/ab/index.html", "state/server/builds-at-once.json", "state/insights/domains.json"] {
            assert!(!may(router, Does::Put, key) && !may(router, Does::Delete, key), "{key}");
        }
        assert!(may(router, Does::Delete, "files/st_1/a.png") && !may(router, Does::Delete, "images/shop/ab"));
        assert!(router.may_object(Does::Put, "forkrail-queue-000000000000-us-east-1", "queue/shop/ab") && !router.may_object(Does::Get, "another", "queue/shop/ab"));

        assert!(router.may_ask("ssm", "GetParameter", &json!({"Name": "/forkrail/files/token-key"})));
        for name in ["/forkrail/env/shop/DATABASE_URL", "/forkrail/web/github-client-secret", "/forkrail/github/private-key"] {
            assert!(!router.may_ask("ssm", "GetParameter", &json!({"Name": name})), "{name}");
        }
        assert!(!router.may_ask("ssm", "GetParametersByPath", &json!({"Path": "/forkrail/files"})));
        assert!(!router.may_ask("ssm", "PutParameter", &json!({"Name": "/forkrail/files/token-key"})));
        assert!(router.may_ask("kms", "Decrypt", &json!({"EncryptionContext": {"forkrail": "drain-secret"}})));
        assert!(!router.may_ask("kms", "Decrypt", &json!({"EncryptionContext": {"forkrail": "webhook-secret"}})) && !router.may_ask("kms", "Decrypt", &json!({})));
        assert!(router.may_ask("dynamodb", "PutItem", &json!({"TableName": "forkrail-queue"})) && !router.may_ask("dynamodb", "Scan", &json!({"TableName": "forkrail-workflows"})));
        assert!(!router.may_ask("dynamodb", "GetItem", &json!({"TableName": "forkrail-web"})) && !router.may_ask("dynamodb", "GetItem", &json!({"TableName": "forkrail-state"})));
        assert!(router.may_ask("sqs", "SendMessage", &json!({"QueueUrl": "https://sqs.us-east-1.amazonaws.com/000000000000/forkrail-events"})));
        assert!(!router.may_ask("sqs", "ReceiveMessage", &json!({"QueueUrl": "https://sqs.us-east-1.amazonaws.com/000000000000/forkrail-events"})));
        assert!(router.may_function(&Method::GET, &["2015-03-31", "functions", "forkrail-app-shop", "configuration"]));
        assert!(!router.may_function(&Method::PUT, &["2015-03-31", "functions", "forkrail-app-shop", "code"]) && !router.may_function(&Method::GET, &["2015-03-31", "functions"]));
        assert!(router.may_schedule(&Method::POST, "/schedules/ab", &json!({"GroupName": "forkrail-queue"})) && !router.may_schedule(&Method::DELETE, "/schedules/ab", &json!({})));
    }

    #[test]
    fn the_dashboard_reads_and_changes_only_its_own_table() {
        let dashboard = Part::Dashboard;
        for key in ["state/routes.json", "state/certs/a.com/cert.pem", "logs/builds/ab.log", "static/manifests/ab.json"] {
            assert!(may(dashboard, Does::Get, key) && !may(dashboard, Does::Put, key) && !may(dashboard, Does::Delete, key), "{key}");
        }
        for key in ["state/certs/a.com/key.pem", "state/certs/account.json", "files/st_1/a.png", "sources/ab.zip"] {
            assert!(!may(dashboard, Does::Get, key), "{key}");
        }
        let ask = |operation: &str, input: Value| dashboard.may_ask("dynamodb", operation, &input);
        assert!(ask("Query", json!({"TableName": "forkrail-state"})) && !ask("PutItem", json!({"TableName": "forkrail-state"})));
        assert!(ask("PutItem", json!({"TableName": "forkrail-web"})) && !ask("Scan", json!({"TableName": "forkrail-web"})) && !ask("DeleteTable", json!({"TableName": "forkrail-web"})));
        assert!(ask("BatchGetItem", json!({"RequestItems": {"forkrail-web": {}, "arn:aws:dynamodb:local:0:table/forkrail-state": {}}})));
        assert!(!ask("BatchWriteItem", json!({"RequestItems": {"forkrail-web": [], "forkrail-state": []}})));
        assert!(ask("TransactWriteItems", json!({"TransactItems": [{"Put": {"TableName": "forkrail-web"}}, {"Put": null, "ConditionCheck": {"TableName": "forkrail-web"}}]})));
        assert!(!ask("TransactWriteItems", json!({"TransactItems": [{"Put": {"TableName": "forkrail-web"}}, {"Put": null, "Update": {"TableName": "forkrail-state"}}]})));
        assert!(!ask("TransactWriteItems", json!({"TransactItems": [{}]})) && !ask("GetItem", json!({})));

        assert!(dashboard.may_ask("ssm", "GetParameter", &json!({"Name": "/forkrail/web/protection-key"})) && !dashboard.may_ask("ssm", "GetParameter", &json!({"Name": "/forkrail/env/shop/DATABASE_URL"})));
        assert!(dashboard.may_ask("kms", "Encrypt", &json!({"KeyId": "alias/forkrail-notify", "EncryptionContext": {"forkrail": "webhook-secret"}})) && !dashboard.may_ask("kms", "Decrypt", &json!({"EncryptionContext": {"forkrail": "webhook-secret"}})));
        assert!(!dashboard.may_ask("sqs", "SendMessage", &json!({"QueueUrl": "https://sqs.us-east-1.amazonaws.com/000000000000/forkrail-events"})));
        assert!(dashboard.may_function(&Method::POST, &["2015-03-31", "functions", "forkrail-control", "invocations"]));
        assert!(!dashboard.may_function(&Method::GET, &["2015-03-31", "functions", "forkrail-app-shop", "configuration"]) && !dashboard.may_function(&Method::GET, &["2015-03-31", "functions", "arn:aws:lambda:local:0:function:forkrail-app-shop", "configuration"]));
        assert!(!dashboard.may_schedule(&Method::GET, "/schedules", &json!({})));
    }
}
