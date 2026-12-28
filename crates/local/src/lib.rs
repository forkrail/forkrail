//! The parts of AWS that forkrail uses, on the server itself: the same requests, answered from one
//! SQLite file and a folder instead of S3, DynamoDB, SSM, KMS, SQS, Scheduler and Lambda.
//!
//! The router, control, the CLI's library and the dashboard talk to AWS in some 350 places. On a
//! server they talk to this instead (`AWS_ENDPOINT_URL`), with the code they have, so what works
//! on AWS works on a server, and a feature is written once. Only the operations and options that
//! forkrail sends are here; any other is refused by name, never half done.
//!
//! It listens on the loopback address, and on the boxes' bridge for the dashboard. Every request is
//! signed as for AWS (`sigv4.rs`), and each part of forkrail has a key of its own that lets it do
//! what its AWS role does and nothing else (`access.rs`).

pub mod access;
mod clock;
mod copy;
mod dynamodb;
mod expression;
mod http;
mod kms;
mod lambda;
mod s3;
mod scheduler;
mod seal;
mod sigv4;
mod sqs;
mod ssm;
mod store;
mod sts;
mod time;
mod unzip;

pub use access::{Access, Part};
pub use clock::{Expiry, keep};
pub use copy::copy_database;
pub use http::serve;
pub use lambda::{Functions, Ready, Running, forget, runtimes, unpack_missing};
pub use store::{Contents, FILE, Hold, Store};

/// The services whose requests are JSON each way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Service {
    DynamoDb,
    Kms,
    Sqs,
}

/// What `store` answers the process that it's in: as over HTTP, with nobody to sign it. A refusal is
/// AWS's code for it, and words.
pub async fn ask(store: &std::sync::Arc<Store>, service: Service, operation: &str, input: serde_json::Value) -> Result<serde_json::Value, (&'static str, String)> {
    let answer = match service {
        Service::DynamoDb => dynamodb::answer(store, operation, input).await,
        Service::Kms => kms::answer(store, operation, input).await,
        Service::Sqs => sqs::answer(store, operation, input).await,
    };
    answer.map_err(|refused| (refused.code, refused.message))
}
