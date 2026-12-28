//! The AWS SDK's own clients against the store, as the router and control use them.

use std::collections::HashMap;
use std::sync::Arc;

use aws_config::{BehaviorVersion, Region, SdkConfig};
use aws_sdk_dynamodb::types::{AttributeDefinition, AttributeValue, GlobalSecondaryIndex, KeySchemaElement, KeyType, Projection, ProjectionType, Put, ReturnValuesOnConditionCheckFailure, ScalarAttributeType, TransactWriteItem, Update};
use aws_sdk_s3::error::ProvideErrorMetadata;
use aws_sdk_s3::presigning::PresigningConfig;
use aws_sdk_s3::primitives::ByteStream;
use aws_sdk_s3::types::{CompletedMultipartUpload, CompletedPart, Delete, MetadataDirective, ObjectIdentifier};
use forkrail_local::{Access, Functions, Part, Ready, Running, Store, serve};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

struct Server {
    config: SdkConfig,
    dir: std::path::PathBuf,
    stop: tokio::sync::watch::Sender<bool>,
    serving: tokio::task::JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

async fn server(name: &str) -> Server {
    let dir = std::env::temp_dir().join(format!("forkrail-local-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let store = Store::open(&dir, &dir.join("code")).unwrap();
    assert!(store.functions.set(Box::new(Own)).is_ok());
    tokio::spawn(forkrail_local::keep(store.clone(), vec![]));
    let (stop, stopping) = tokio::sync::watch::channel(false);
    let serving = tokio::spawn(serve(listener, store, Arc::new(Access::new([(Part::Test, "AKIDTEST".into(), "secret/key+".into())])), stopping));
    Server { config: config(&endpoint, "secret/key+").await, dir, stop, serving }
}

/// Two of forkrail's own functions: one answers with what it's given, one always fails.
struct Own;

impl Functions for Own {
    fn invoke(&self, _: Part, function: &str, payload: bytes::Bytes) -> Option<Running> {
        match function {
            "echo" => Some(Box::pin(async move { Ok(payload.to_vec()) })),
            "fails" => Some(Box::pin(async { Err(serde_json::json!({"errorMessage": "no", "errorType": "Error"})) })),
            _ => None,
        }
    }

    fn runs_on(&self, runtime: &str) -> Ready {
        let missing = runtime.starts_with("ruby");
        Box::pin(async move { if missing { Err("a server has no Ruby".to_owned()) } else { Ok(()) } })
    }
}

async fn config(endpoint: &str, secret: &str) -> SdkConfig {
    aws_config::defaults(BehaviorVersion::latest())
        .region(Region::new("local"))
        .endpoint_url(endpoint)
        .credentials_provider(aws_sdk_s3::config::Credentials::new("AKIDTEST", secret, None, None, "test"))
        .load()
        .await
}

fn files(dir: &std::path::Path) -> usize {
    std::fs::read_dir(dir.join("files")).unwrap().map(|d| std::fs::read_dir(d.unwrap().path()).unwrap().count()).sum()
}

/// Removing replaced files happens after the answer.
async fn settled(dir: &std::path::Path, expected: usize) {
    for _ in 0..100 {
        if files(dir) == expected {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(files(dir), expected);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stop_lets_a_file_arrive() {
    let mut server = server("stop").await;
    let s3 = aws_sdk_s3::Client::new(&server.config);
    // More than the sockets between them hold.
    let big = vec![7u8; 32 << 20];
    s3.put_object().bucket("b").key("big").body(big.clone().into()).send().await.unwrap();
    // Someone who waits for a change, as the router does for its table, holds nothing up.
    let tag = s3.head_object().bucket("b").key("big").send().await.unwrap().e_tag().unwrap().to_owned();
    let waits = s3.get_object().bucket("b").key("big").if_none_match(tag).customize().mutate_request(|r| _ = r.headers_mut().insert("x-forkrail-wait", "20")).send();
    tokio::spawn(waits);
    let mut got = s3.get_object().bucket("b").key("big").send().await.unwrap().body;
    let mut arrived = got.next().await.unwrap().unwrap().len();
    server.stop.send_replace(true);
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(!server.serving.is_finished(), "it waits for the file");
    while let Some(part) = got.next().await {
        arrived += part.unwrap().len();
    }
    assert_eq!(arrived, big.len());
    // The connection from before isn't used again, and nobody takes a new one.
    tokio::time::timeout(std::time::Duration::from_secs(1), &mut server.serving).await.expect("nothing is under way").unwrap();
    assert!(s3.head_object().bucket("b").key("big").send().await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn objects() {
    let server = server("objects").await;
    let s3 = aws_sdk_s3::Client::new(&server.config);
    let big: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
    for (key, body) in [("small", b"hello".to_vec()), ("empty", vec![]), ("a folder/ü &+?.txt", big.clone())] {
        let put = s3.put_object().bucket("b").key(key).content_type("text/plain").cache_control("no-store").metadata("made-by", "x").body(body.clone().into()).send().await.unwrap();
        let got = s3.get_object().bucket("b").key(key).send().await.unwrap();
        assert_eq!(got.e_tag(), put.e_tag());
        assert_eq!((got.content_type(), got.cache_control(), got.content_encoding()), (Some("text/plain"), Some("no-store"), None));
        assert_eq!(got.metadata().unwrap()["made-by"], "x");
        assert!(got.body.collect().await.unwrap().into_bytes() == body, "{key}");
        let head = s3.head_object().bucket("b").key(key).send().await.unwrap();
        assert_eq!(head.content_length(), Some(body.len() as i64));
        assert!(head.last_modified().is_some());
    }
    // The MD5 of "hello", as S3 has it.
    assert_eq!(s3.head_object().bucket("b").key("small").send().await.unwrap().e_tag(), Some("\"5d41402abc4b2a76b9719d911017c592\""));
    let part = s3.get_object().bucket("b").key("a folder/ü &+?.txt").range("bytes=1000000-1999999").send().await.unwrap();
    assert_eq!(part.content_range(), Some("bytes 1000000-1999999/3000000"));
    assert!(part.body.collect().await.unwrap().into_bytes() == big[1_000_000..2_000_000]);

    // From a file, which the SDK sends in chunks with a checksum after them.
    let path = server.dir.join("sent");
    std::fs::write(&path, &big).unwrap();
    s3.put_object().bucket("b").key("sent").body(ByteStream::from_path(&path).await.unwrap()).send().await.unwrap();
    let got = s3.get_object().bucket("b").key("sent").send().await.unwrap();
    assert!(got.content_encoding().is_none());
    assert!(got.body.collect().await.unwrap().into_bytes() == big);

    // Replaced or deleted, a file goes; copied, it stays for the copy.
    assert_eq!(files(&server.dir), 2);
    s3.copy_object().bucket("b2").key("copy").copy_source("b/sent").send().await.unwrap();
    s3.put_object().bucket("b").key("sent").body(b"now small".to_vec().into()).send().await.unwrap();
    s3.delete_object().bucket("b").key("a folder/ü &+?.txt").send().await.unwrap();
    settled(&server.dir, 1).await;
    let copy = s3.get_object().bucket("b2").key("copy").send().await.unwrap();
    assert!(copy.body.collect().await.unwrap().into_bytes() == big);
    s3.copy_object().bucket("b2").key("small").copy_source("b/small").metadata_directive(MetadataDirective::Replace).content_type("a/b").send().await.unwrap();
    let copy = s3.head_object().bucket("b2").key("small").send().await.unwrap();
    assert_eq!((copy.content_type(), copy.cache_control(), copy.content_length()), (Some("a/b"), None, Some(5)));

    let missing = s3.get_object().bucket("b").key("missing").send().await.unwrap_err();
    assert!(missing.as_service_error().unwrap().is_no_such_key());
    assert!(s3.head_object().bucket("b").key("missing").send().await.unwrap_err().as_service_error().unwrap().is_not_found());
    s3.delete_object().bucket("b").key("missing").send().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn conditional_writes_and_reads() {
    let server = server("conditions").await;
    let s3 = aws_sdk_s3::Client::new(&server.config);
    let put = |body: &str| s3.put_object().bucket("b").key("k").body(body.as_bytes().to_vec().into());
    let first = put("1").if_none_match("*").send().await.unwrap().e_tag().unwrap().to_owned();
    let code = |e: aws_sdk_s3::error::SdkError<aws_sdk_s3::operation::put_object::PutObjectError>| (e.raw_response().unwrap().status().as_u16(), e.code().unwrap().to_owned());
    assert_eq!(code(put("2").if_none_match("*").send().await.unwrap_err()), (412, "PreconditionFailed".into()));
    let second = put("2").if_match(&first).send().await.unwrap().e_tag().unwrap().to_owned();
    assert_eq!(code(put("3").if_match(&first).send().await.unwrap_err()), (412, "PreconditionFailed".into()));
    let get = s3.get_object().bucket("b").key("k").if_none_match(&second).send().await.unwrap_err();
    assert_eq!(get.raw_response().unwrap().status().as_u16(), 304);
    assert!(s3.delete_object().bucket("b").key("k").if_match(&first).send().await.is_err());
    s3.delete_object().bucket("b").key("k").if_match(&second).send().await.unwrap();
    assert_eq!(code(put("4").if_match(&second).send().await.unwrap_err()), (404, "NoSuchKey".into()));

    // A reader that has the version there is can wait for the next.
    s3.put_object().bucket("b").key("state/table").body(b"1".to_vec().into()).send().await.unwrap();
    let has = s3.head_object().bucket("b").key("state/table").send().await.unwrap().e_tag().unwrap().to_owned();
    let wait = |etag: &str, seconds: &'static str| {
        let asked = s3.head_object().bucket("b").key("state/table").if_none_match(etag).customize();
        tokio::spawn(asked.mutate_request(move |r| _ = r.headers_mut().insert("x-forkrail-wait", seconds)).send())
    };
    let (began, waiting) = (std::time::Instant::now(), wait(&has, "20"));
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    s3.put_object().bucket("b").key("state/other").body(b"x".to_vec().into()).send().await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(!waiting.is_finished());
    let next = s3.put_object().bucket("b").key("state/table").body(b"2".to_vec().into()).send().await.unwrap();
    assert_eq!(waiting.await.unwrap().unwrap().e_tag(), next.e_tag());
    assert!(began.elapsed() < std::time::Duration::from_secs(5));
    assert_eq!(wait(&has, "20").await.unwrap().unwrap().e_tag(), next.e_tag());
    let same = wait(next.e_tag().unwrap(), "1").await.unwrap().unwrap_err();
    assert_eq!(same.raw_response().unwrap().status().as_u16(), 304);

    // One of many at once.
    let tries: Vec<_> = (0..20).map(|i| put(&i.to_string()).if_none_match("*").send()).map(tokio::spawn).collect();
    let mut won = 0;
    for t in tries {
        won += usize::from(t.await.unwrap().is_ok());
    }
    assert_eq!(won, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn lists() {
    let server = server("lists").await;
    let s3 = aws_sdk_s3::Client::new(&server.config);
    let mut keys: Vec<String> = (0..25).map(|i| format!("p/{i:02}")).collect();
    keys.extend(["p/dir/a", "p/dir/b", "p/dir2/a", "p/z&<é", "q"].map(str::to_owned));
    for key in &keys {
        s3.put_object().bucket("b").key(key).body(b"x".to_vec().into()).send().await.unwrap();
    }
    let mut seen = Vec::new();
    let mut pages = s3.list_objects_v2().bucket("b").prefix("p/").max_keys(7).into_paginator().send();
    while let Some(page) = pages.next().await {
        let page = page.unwrap();
        assert!(page.contents().len() <= 7);
        seen.extend(page.contents().iter().map(|o| o.key().unwrap().to_owned()));
    }
    assert_eq!(seen, keys[..29]);
    for max in [1, 2, 1000] {
        let (mut objects, mut folders) = (Vec::new(), Vec::new());
        let mut pages = s3.list_objects_v2().bucket("b").prefix("p/").delimiter("/").start_after("p/23").max_keys(max).into_paginator().send();
        while let Some(page) = pages.next().await {
            let page = page.unwrap();
            objects.extend(page.contents().iter().map(|o| o.key().unwrap().to_owned()));
            folders.extend(page.common_prefixes().iter().map(|p| p.prefix().unwrap().to_owned()));
        }
        assert_eq!((objects, folders), (vec!["p/24".into(), "p/z&<é".into()], vec!["p/dir/".into(), "p/dir2/".into()]), "{max} at a time");
    }
    let gone = ["p/z&<é", "q", "never"].map(|k| ObjectIdentifier::builder().key(k).build().unwrap());
    s3.delete_objects().bucket("b").delete(Delete::builder().set_objects(Some(gone.to_vec())).quiet(true).build().unwrap()).send().await.unwrap();
    assert_eq!(s3.list_objects_v2().bucket("b").send().await.unwrap().key_count(), Some(28));
    assert_eq!(s3.list_objects_v2().bucket("other").send().await.unwrap().key_count(), Some(0));
}

#[tokio::test(flavor = "multi_thread")]
async fn uploads_in_parts() {
    let server = server("parts").await;
    let s3 = aws_sdk_s3::Client::new(&server.config);
    let id = s3.create_multipart_upload().bucket("b").key("big").content_type("video/mp4").send().await.unwrap().upload_id().unwrap().to_owned();
    let mut parts = Vec::new();
    for (n, size) in [(1, 100_000), (2, 5)] {
        let out = s3.upload_part().bucket("b").key("big").upload_id(&id).part_number(n).body(vec![n as u8; size].into()).send().await.unwrap();
        parts.push(CompletedPart::builder().part_number(n).e_tag(out.e_tag().unwrap()).build());
    }
    let done = CompletedMultipartUpload::builder().set_parts(Some(parts)).build();
    let end = s3.complete_multipart_upload().bucket("b").key("big").upload_id(&id).multipart_upload(done.clone()).send().await.unwrap();
    assert!(end.e_tag().unwrap().ends_with("-2\""));
    let got = s3.get_object().bucket("b").key("big").send().await.unwrap();
    assert_eq!((got.content_length(), got.content_type()), (Some(100_005), Some("video/mp4")));
    assert_eq!(got.body.collect().await.unwrap().into_bytes()[99_998..], [1, 1, 2, 2, 2, 2, 2]);
    settled(&server.dir, 1).await;
    assert!(s3.complete_multipart_upload().bucket("b").key("big").upload_id(&id).multipart_upload(done).send().await.is_err());
    let id = s3.create_multipart_upload().bucket("b").key("big").send().await.unwrap().upload_id().unwrap().to_owned();
    s3.upload_part().bucket("b").key("big").upload_id(&id).part_number(1).body(vec![0; 9].into()).send().await.unwrap();
    s3.abort_multipart_upload().bucket("b").key("big").upload_id(&id).send().await.unwrap();
    settled(&server.dir, 1).await;
}

/// A request without the SDK, as a browser or curl sends it.
async fn plain(uri: &str, method: &str, headers: &[(&str, &str)], body: &[u8]) -> String {
    let rest = uri.strip_prefix("http://").unwrap();
    let (host, path) = rest.split_once('/').unwrap();
    let mut stream = tokio::net::TcpStream::connect(host).await.unwrap();
    let headers: String = headers.iter().filter(|(n, _)| *n != "host" && *n != "content-length").map(|(n, v)| format!("{n}: {v}\r\n")).collect();
    stream.write_all(format!("{method} /{path} HTTP/1.1\r\nhost: {host}\r\nconnection: close\r\ncontent-length: {}\r\n{headers}\r\n", body.len()).as_bytes()).await.unwrap();
    stream.write_all(body).await.unwrap();
    let mut out = String::new();
    stream.read_to_string(&mut out).await.unwrap();
    out
}

#[tokio::test(flavor = "multi_thread")]
async fn only_a_right_signature_gets_in() {
    let server = server("signatures").await;
    let s3 = aws_sdk_s3::Client::new(&server.config);
    let endpoint = server.config.endpoint_url().unwrap().to_owned();
    let wrong = config(&endpoint, "another").await;
    let e = aws_sdk_s3::Client::new(&wrong).get_object().bucket("b").key("k").send().await.unwrap_err();
    assert_eq!(e.code(), Some("SignatureDoesNotMatch"));
    let e = aws_sdk_dynamodb::Client::new(&wrong).get_item().table_name("t").key("pk", AttributeValue::S("a".into())).send().await.unwrap_err();
    assert_eq!(e.code(), Some("SignatureDoesNotMatch"));

    let hour = || PresigningConfig::expires_in(std::time::Duration::from_secs(3600)).unwrap();
    let put = s3.put_object().bucket("b").key("up load").content_type("text/x").content_length(5).presigned(hour()).await.unwrap();
    let headers: Vec<_> = put.headers().collect();
    let answer = plain(put.uri(), "PUT", &headers, b"bytes").await;
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    // Nor may who has the address say more than was signed: S3 would copy that object there.
    let more: Vec<_> = headers.iter().copied().chain([("x-amz-copy-source", "b/secret")]).collect();
    let answer = plain(put.uri(), "PUT", &more, b"bytes").await;
    assert!(answer.starts_with("HTTP/1.1 403"), "{answer}");
    // An address for one file takes no other, of the same length either.
    let one = s3.put_object().bucket("b").key("one").content_length(5).checksum_sha256("J3CJ2RwL308uaGK6fkoHYFEZQx9dE/cm3TUrBvGyBqk=").presigned(hour()).await.unwrap();
    let headers: Vec<_> = one.headers().collect();
    for (bytes, status) in [(b"other", 400), (b"bytes", 200)] {
        let answer = plain(one.uri(), "PUT", &headers, bytes).await;
        assert!(answer.starts_with(&format!("HTTP/1.1 {status}")), "{answer}");
    }
    let get = s3.get_object().bucket("b").key("up load").response_content_disposition("attachment").presigned(hour()).await.unwrap();
    let answer = plain(get.uri(), "GET", &[], b"").await;
    assert!(answer.starts_with("HTTP/1.1 200") && answer.contains("content-disposition: attachment") && answer.ends_with("bytes"), "{answer}");
    // For another key, another method, or longer than it was given for.
    for (uri, method) in [(get.uri().replace("up%20load", "other"), "GET"), (get.uri().to_owned(), "DELETE"), (get.uri().replace("X-Amz-Expires=3600", "X-Amz-Expires=9999"), "GET")] {
        let answer = plain(&uri, method, &[], b"").await;
        assert!(answer.starts_with("HTTP/1.1 403"), "{answer}");
    }
    // Nothing is there for who doesn't sign, whatever it looks like.
    for path in ["/b/up%20load", "/", "/b?list-type=2", "/2015-03-31/functions/", "/%ff"] {
        let answer = plain(&format!("{endpoint}{path}"), "GET", &[], b"").await;
        assert!(answer.starts_with("HTTP/1.1 40") && !answer.contains("bytes\r\n"), "{path}: {answer}");
    }
}

fn s(text: &str) -> AttributeValue {
    AttributeValue::S(text.to_owned())
}

fn n(number: i64) -> AttributeValue {
    AttributeValue::N(number.to_string())
}

fn schema(name: &str, kind: KeyType) -> KeySchemaElement {
    KeySchemaElement::builder().attribute_name(name).key_type(kind).build().unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn tables() {
    let server = server("tables").await;
    let db = aws_sdk_dynamodb::Client::new(&server.config);
    let attribute = |name: &str| AttributeDefinition::builder().attribute_name(name).attribute_type(ScalarAttributeType::S).build().unwrap();
    let index = GlobalSecondaryIndex::builder()
        .index_name("by-kind")
        .key_schema(schema("kind", KeyType::Hash))
        .key_schema(schema("sk", KeyType::Range))
        .projection(Projection::builder().projection_type(ProjectionType::Include).non_key_attributes("v").build())
        .build()
        .unwrap();
    db.create_table()
        .table_name("t")
        .key_schema(schema("pk", KeyType::Hash))
        .key_schema(schema("sk", KeyType::Range))
        .set_attribute_definitions(Some(["pk", "sk", "kind"].map(attribute).to_vec()))
        .global_secondary_indexes(index)
        .send()
        .await
        .unwrap();
    assert!(db.get_item().table_name("missing").key("pk", s("a")).send().await.unwrap_err().as_service_error().unwrap().is_resource_not_found_exception());

    for i in 0..30 {
        let kind = if i % 3 == 0 { "third" } else { "other" };
        let mut put = db.put_item().table_name("t").item("pk", s("p")).item("sk", s(&format!("e/{i:02}"))).item("v", n(i)).item("doc", s(&"x".repeat(100)));
        if i != 9 {
            put = put.item("kind", s(kind));
        }
        put.send().await.unwrap();
    }
    db.put_item().table_name("t").item("pk", s("p")).item("sk", s("f")).item("v", n(0)).send().await.unwrap();
    let ask = |condition: &str, values: &[(&str, AttributeValue)]| {
        db.query().table_name("t").key_condition_expression(condition).set_expression_attribute_values(Some(values.iter().map(|(k, v)| ((*k).to_owned(), v.clone())).collect()))
    };
    let sorts = |items: &[HashMap<String, AttributeValue>]| items.iter().map(|i| i["sk"].as_s().unwrap().clone()).collect::<Vec<_>>();
    let all: Vec<_> = ask("pk = :p AND begins_with(sk, :s)", &[(":p", s("p")), (":s", s("e/"))]).limit(7).into_paginator().items().send().collect::<Result<Vec<_>, _>>().await.unwrap();
    assert_eq!(sorts(&all), (0..30).map(|i| format!("e/{i:02}")).collect::<Vec<_>>());
    let back = ask("pk = :p AND sk BETWEEN :a AND :b", &[(":p", s("p")), (":a", s("e/05")), (":b", s("e/09"))]).scan_index_forward(false).limit(3).send().await.unwrap();
    assert_eq!(sorts(back.items()), ["e/09", "e/08", "e/07"]);
    // An index holds the items that have its key, and of them what it was told to.
    let third: Vec<_> = ask("kind = :k", &[(":k", s("third"))]).index_name("by-kind").limit(4).into_paginator().items().send().collect::<Result<Vec<_>, _>>().await.unwrap();
    assert_eq!(sorts(&third), ["e/00", "e/03", "e/06", "e/12", "e/15", "e/18", "e/21", "e/24", "e/27"]);
    assert!(third[0].contains_key("v") && !third[0].contains_key("doc"));
    let filtered = ask("pk = :p", &[(":p", s("p")), (":n", n(9))]).filter_expression("v > :n").projection_expression("sk").send().await.unwrap();
    assert_eq!((filtered.count(), filtered.scanned_count()), (20, 31));
    assert_eq!(filtered.items()[0].len(), 1);

    // Conditions: what they protect stays, and the caller learns what was there.
    let put = || db.put_item().table_name("t").item("pk", s("p")).item("sk", s("e/00")).condition_expression("attribute_not_exists(pk)");
    let e = put().return_values_on_condition_check_failure(ReturnValuesOnConditionCheckFailure::AllOld).send().await.unwrap_err().into_service_error();
    let aws_sdk_dynamodb::operation::put_item::PutItemError::ConditionalCheckFailedException(failed) = e else { panic!("{e:?}") };
    assert_eq!(failed.item().unwrap()["v"], n(0));
    let update = db
        .update_item()
        .table_name("t")
        .key("pk", s("p"))
        .key("sk", s("e/03"))
        .update_expression("SET v = v + :one, kind = :k")
        .expression_attribute_values(":one", n(1))
        .expression_attribute_values(":k", s("other"))
        .return_values(aws_sdk_dynamodb::types::ReturnValue::UpdatedNew)
        .send()
        .await
        .unwrap();
    assert_eq!(update.attributes().unwrap()["v"], n(4));
    let third = ask("kind = :k", &[(":k", s("third"))]).index_name("by-kind").send().await.unwrap();
    assert_eq!(sorts(third.items())[..2], ["e/00", "e/06"]);

    // All of a transaction, or nothing.
    let new = TransactWriteItem::builder().put(Put::builder().table_name("t").item("pk", s("q")).item("sk", s("1")).build().unwrap()).build();
    let wrong = Update::builder()
        .table_name("t")
        .key("pk", s("p"))
        .key("sk", s("e/00"))
        .update_expression("SET v = :v")
        .condition_expression("v = :nine")
        .expression_attribute_values(":v", n(1))
        .expression_attribute_values(":nine", n(9));
    let e = db.transact_write_items().transact_items(new.clone()).transact_items(TransactWriteItem::builder().update(wrong.build().unwrap()).build()).send().await.unwrap_err().into_service_error();
    let aws_sdk_dynamodb::operation::transact_write_items::TransactWriteItemsError::TransactionCanceledException(e) = e else { panic!("{e:?}") };
    assert_eq!(e.cancellation_reasons().iter().map(|r| r.code().unwrap()).collect::<Vec<_>>(), ["None", "ConditionalCheckFailed"]);
    let there = || db.get_item().table_name("t").key("pk", s("q")).key("sk", s("1")).send();
    assert!(there().await.unwrap().item().is_none());
    db.transact_write_items().transact_items(new).send().await.unwrap();
    assert!(there().await.unwrap().item().is_some());
    db.delete_item().table_name("t").key("pk", s("q")).key("sk", s("1")).send().await.unwrap();
    assert_eq!(db.scan().table_name("t").into_paginator().items().send().collect::<Result<Vec<_>, _>>().await.unwrap().len(), 31);
    let described = db.describe_table().table_name("t").send().await.unwrap();
    assert_eq!(described.table().unwrap().item_count(), Some(31));
}

#[tokio::test(flavor = "multi_thread")]
async fn parameters_and_keys() {
    let server = server("parameters").await;
    let ssm = aws_sdk_ssm::Client::new(&server.config);
    use aws_sdk_ssm::types::ParameterType;
    for i in 0..13 {
        ssm.put_parameter().name(format!("/forkrail/env/shop/K{i:02}")).value(format!("secret-{i}")).r#type(ParameterType::SecureString).send().await.unwrap();
    }
    ssm.put_parameter().name("/forkrail/env/shop/preview/K").value("nested").r#type(ParameterType::SecureString).send().await.unwrap();
    ssm.put_parameter().name("/forkrail/env/shop2/K").value("other").r#type(ParameterType::String).send().await.unwrap();
    let list = async |recursive| {
        let mut pages = ssm.get_parameters_by_path().path("/forkrail/env/shop").recursive(recursive).with_decryption(true).into_paginator().send();
        let mut out = Vec::new();
        while let Some(page) = pages.next().await {
            out.extend(page.unwrap().parameters().iter().map(|p| (p.name().unwrap().rsplit('/').next().unwrap().to_owned(), p.value().unwrap().to_owned())));
        }
        out
    };
    let flat = list(false).await;
    assert_eq!((flat.len(), flat[12].clone()), (13, ("K12".into(), "secret-12".into())));
    assert_eq!(list(true).await.len(), 14);
    let e = ssm.put_parameter().name("/forkrail/env/shop/K00").value("x").r#type(ParameterType::SecureString).send().await.unwrap_err();
    assert!(e.as_service_error().unwrap().is_parameter_already_exists());
    let out = ssm.put_parameter().name("/forkrail/env/shop/K00").value("new").overwrite(true).send().await.unwrap();
    assert_eq!(out.version(), 2);
    let get = |open: bool| ssm.get_parameter().name("/forkrail/env/shop/K00").with_decryption(open).send();
    assert_eq!(get(true).await.unwrap().parameter().unwrap().value(), Some("new"));
    assert!(!get(false).await.unwrap().parameter().unwrap().value().unwrap().contains("new"));
    ssm.delete_parameter().name("/forkrail/env/shop/K00").send().await.unwrap();
    assert!(get(true).await.unwrap_err().as_service_error().unwrap().is_parameter_not_found());
    // Nothing secret is in the files as it is.
    let disk: Vec<u8> = ["store.db", "store.db-wal"].iter().flat_map(|f| std::fs::read(server.dir.join(f)).unwrap_or_default()).collect();
    assert!(disk.windows(5).any(|w| w == b"other") && !disk.windows(9).any(|w| w == b"secret-12"));

    let kms = aws_sdk_kms::Client::new(&server.config);
    let sealed = kms.encrypt().key_id("alias/forkrail-env").plaintext(b"hush".to_vec().into()).encryption_context("team", "a").send().await.unwrap().ciphertext_blob().unwrap().clone();
    let open = |team: &str| kms.decrypt().key_id("alias/forkrail-env").ciphertext_blob(sealed.clone()).encryption_context("team", team).send();
    assert_eq!(open("a").await.unwrap().plaintext().unwrap().as_ref(), b"hush");
    assert!(open("b").await.unwrap_err().as_service_error().unwrap().is_invalid_ciphertext_exception());
    let described = kms.describe_key().key_id("alias/forkrail-env").send().await.unwrap();
    assert_eq!(described.key_metadata().unwrap().arn(), Some("arn:aws:kms:local:000000000000:alias/forkrail-env"));
}

#[tokio::test(flavor = "multi_thread")]
async fn queues() {
    use aws_sdk_sqs::types::{MessageSystemAttributeName, QueueAttributeName};
    let server = server("queues").await;
    let sqs = aws_sdk_sqs::Client::new(&server.config);
    let dead = sqs.create_queue().queue_name("dead").send().await.unwrap().queue_url().unwrap().to_owned();
    let url = sqs
        .create_queue()
        .queue_name("q")
        .attributes(QueueAttributeName::RedrivePolicy, r#"{"deadLetterTargetArn":"arn:aws:sqs:local:000000000000:dead","maxReceiveCount":2}"#)
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();
    let missing = sqs.send_message().queue_url(url.replace("/q", "/other")).message_body("x").send().await.unwrap_err();
    assert!(missing.as_service_error().unwrap().is_queue_does_not_exist());
    let take = async |url: &str, wait: i32, hidden: i32| {
        let out = sqs.receive_message().queue_url(url).wait_time_seconds(wait).visibility_timeout(hidden).max_number_of_messages(10);
        out.message_system_attribute_names(MessageSystemAttributeName::ApproximateReceiveCount).send().await.unwrap().messages.unwrap_or_default()
    };
    // A reader that waits has a message as soon as it's there, and when a delayed one is due.
    for delay in [0, 1] {
        let started = std::time::Instant::now();
        let (got, _) = tokio::join!(take(&url, 10, 30), async {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            sqs.send_message().queue_url(&url).message_body("hello").delay_seconds(delay).send().await.unwrap();
        });
        assert_eq!(got[0].body(), Some("hello"));
        let took = started.elapsed().as_millis() as i32;
        assert!((delay * 1000 + 100..delay * 1000 + 900).contains(&took), "{took} ms");
        assert!(take(&url, 0, 30).await.is_empty());
        sqs.delete_message().queue_url(&url).receipt_handle(got[0].receipt_handle().unwrap()).send().await.unwrap();
    }
    // Not deleted, it comes back; read too often, it goes to the dead ones.
    sqs.send_message().queue_url(&url).message_body("bad").send().await.unwrap();
    let first = take(&url, 0, 30).await;
    let handle = first[0].receipt_handle().unwrap();
    sqs.change_message_visibility().queue_url(&url).receipt_handle(handle).visibility_timeout(0).send().await.unwrap();
    let second = take(&url, 0, 0).await;
    assert_eq!(second[0].attributes().unwrap()[&MessageSystemAttributeName::ApproximateReceiveCount], "2");
    // Its first reader can no longer delete it.
    sqs.delete_message().queue_url(&url).receipt_handle(handle).send().await.unwrap();
    assert!(take(&url, 0, 0).await.is_empty());
    assert_eq!(take(&dead, 0, 0).await[0].body(), Some("bad"));
    let counts = sqs.get_queue_attributes().queue_url(&dead).attribute_names(QueueAttributeName::All).send().await.unwrap();
    assert_eq!(counts.attributes().unwrap()[&QueueAttributeName::ApproximateNumberOfMessages], "1");
}

fn package(files: &[(&str, &str)]) -> Vec<u8> {
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (name, body) in files {
        zip.start_file(*name, zip::write::SimpleFileOptions::default()).unwrap();
        std::io::Write::write_all(&mut zip, body.as_bytes()).unwrap();
    }
    zip.finish().unwrap().into_inner()
}

#[tokio::test(flavor = "multi_thread")]
async fn functions() {
    use aws_sdk_lambda::client::Waiters;
    use aws_sdk_lambda::primitives::Blob;
    use aws_sdk_lambda::types::{Architecture, Environment, FunctionCode, InvocationType, LayerVersionContentInput, Runtime};
    use forkrail_common::boxes::{code_folder, layers_folder};

    let server = server("functions").await;
    let (lambda, s3) = (aws_sdk_lambda::Client::new(&server.config), aws_sdk_s3::Client::new(&server.config));
    let code = server.dir.join("code");
    let folders = || std::fs::read_dir(&code).unwrap().count();

    let layer = |files: &[(&str, &str)]| lambda.publish_layer_version().layer_name("env").content(LayerVersionContentInput::builder().zip_file(Blob::new(package(files))).build()).send();
    let first = layer(&[("forkrail/env", "one"), ("shared", "one")]).await.unwrap();
    let second = layer(&[("shared", "two")]).await.unwrap();
    let arns = [first.layer_version_arn().unwrap(), second.layer_version_arn().unwrap()].map(str::to_owned);
    assert_eq!((first.version(), second.version()), (1, 2));

    // A small package in the request, and one from the bucket.
    let made = lambda
        .create_function()
        .function_name("app-shop")
        .runtime(Runtime::Nodejs24x)
        .role("arn:aws:iam::000000000000:role/worker")
        .handler("x")
        .architectures(Architecture::X8664)
        .memory_size(1024)
        .environment(Environment::builder().variables("SECRET", "hush").build())
        .code(FunctionCode::builder().zip_file(Blob::new(package(&[("app/server.js", "1")]))).build())
        .set_layers(Some(arns.to_vec()))
        .tags("project", "shop")
        .send()
        .await
        .unwrap();
    assert_eq!((made.version(), made.state().map(|s| s.as_str())), (Some("$LATEST"), Some("Active")));
    let one = code_folder(made.code_sha256().unwrap());
    assert_eq!(std::fs::read_to_string(code.join(&one).join("app/server.js")).unwrap(), "1");
    let opt = code.join(layers_folder(made.layers().iter().filter_map(|l| l.arn())).unwrap());
    assert_eq!((std::fs::read_to_string(opt.join("shared")).unwrap(), std::fs::read_to_string(opt.join("forkrail/env")).unwrap()), ("two".into(), "one".into()));
    lambda.wait_until_function_active_v2().function_name("app-shop").wait(std::time::Duration::from_secs(5)).await.unwrap();
    let again = lambda.create_function().function_name("app-shop").role("r").code(FunctionCode::builder().zip_file(Blob::new(package(&[]))).build()).send().await.unwrap_err();
    assert!(again.into_service_error().is_resource_conflict_exception());
    let ruby = lambda.create_function().function_name("ruby").runtime(Runtime::Ruby34).role("r").code(FunctionCode::builder().zip_file(Blob::new(package(&[]))).build()).send().await.unwrap_err();
    assert!(ruby.into_service_error().is_invalid_parameter_value_exception(), "nothing runs it here");

    let v1 = lambda.publish_version().function_name("app-shop").code_sha256(made.code_sha256().unwrap()).send().await.unwrap();
    assert_eq!(v1.version(), Some("1"));
    s3.put_object().bucket("b").key("two.zip").body(package(&[("app/server.js", "2")]).into()).send().await.unwrap();
    let updated = lambda.update_function_code().function_name("app-shop").s3_bucket("b").s3_key("two.zip").send().await.unwrap();
    let stale = lambda.publish_version().function_name("app-shop").code_sha256(made.code_sha256().unwrap()).send().await.unwrap_err();
    assert!(stale.into_service_error().is_precondition_failed_exception());
    let changed = lambda.update_function_configuration().function_name("app-shop").memory_size(512).set_layers(Some(vec![])).send().await.unwrap();
    let v2 = lambda.publish_version().function_name("app-shop").revision_id(changed.revision_id().unwrap()).send().await.unwrap();

    // Each version stays as it was published.
    let get = async |qualifier: &str| lambda.get_function_configuration().function_name("arn:aws:lambda:local:000000000000:function:app-shop").qualifier(qualifier).send().await;
    let (v1, v2) = (get(v1.version().unwrap()).await.unwrap(), get(v2.version().unwrap()).await.unwrap());
    assert_eq!((v1.memory_size(), v1.layers().len(), v1.code_sha256()), (Some(1024), 2, made.code_sha256()));
    assert_eq!((v2.memory_size(), v2.layers().len(), v2.code_sha256()), (Some(512), 0, updated.code_sha256()));
    assert_eq!(v2.environment().unwrap().variables().unwrap()["SECRET"], "hush");
    assert!(get("9").await.unwrap_err().into_service_error().is_resource_not_found_exception());
    assert_eq!(lambda.get_function().function_name("app-shop").send().await.unwrap().tags().unwrap()["project"], "shop");
    // Two packages, the layers together, and what the refused function would have had.
    assert_eq!(folders(), 4);
    // Secrets aren't readable in the database's file, or beside it.
    for file in ["store.db", "store.db-wal"] {
        assert!(!std::fs::read(server.dir.join(file)).unwrap().windows(4).any(|w| w == b"hush"), "{file}");
    }

    lambda.put_function_concurrency().function_name("app-shop").reserved_concurrent_executions(0).send().await.unwrap();
    assert_eq!(lambda.get_function_concurrency().function_name("app-shop").send().await.unwrap().reserved_concurrent_executions(), Some(0));
    lambda.delete_function_concurrency().function_name("app-shop").send().await.unwrap();
    assert_eq!(lambda.get_function_concurrency().function_name("app-shop").send().await.unwrap().reserved_concurrent_executions(), None);
    assert_eq!(lambda.list_functions().send().await.unwrap().functions().len(), 1);
    assert_eq!(lambda.list_layer_versions().layer_name("env").send().await.unwrap().layer_versions()[0].version(), 2);
    assert_eq!(lambda.list_layers().send().await.unwrap().layers().len(), 1);
    lambda.delete_layer_version().layer_name("env").version_number(2).send().await.unwrap();

    lambda.delete_function().function_name("app-shop").qualifier("1").send().await.unwrap();
    assert!(get("1").await.is_err() && get("2").await.is_ok());
    // A number isn't given again.
    lambda.delete_function().function_name("app-shop").qualifier("2").send().await.unwrap();
    assert_eq!(lambda.publish_version().function_name("app-shop").send().await.unwrap().version(), Some("3"));
    lambda.delete_function().function_name("app-shop").send().await.unwrap();
    assert!(get("3").await.is_err());

    // Forkrail's own.
    let call = |name: &str, kind: InvocationType| lambda.invoke().function_name(name).invocation_type(kind).payload(Blob::new(r#"{"a":1}"#)).send();
    let answer = call("echo", InvocationType::RequestResponse).await.unwrap();
    assert_eq!((answer.status_code(), answer.function_error(), answer.payload().unwrap().as_ref()), (200, None, &br#"{"a":1}"#[..]));
    let failed = call("fails", InvocationType::RequestResponse).await.unwrap();
    assert_eq!(failed.function_error(), Some("Unhandled"));
    assert_eq!(call("echo", InvocationType::Event).await.unwrap().status_code(), 202);
    assert!(call("other", InvocationType::Event).await.unwrap_err().into_service_error().is_resource_not_found_exception());
    let me = aws_sdk_sts::Client::new(&server.config).get_caller_identity().send().await.unwrap();
    assert_eq!((me.account(), me.arn()), (Some("000000000000"), Some("arn:aws:iam::000000000000:user/test")));
}

#[tokio::test(flavor = "multi_thread")]
async fn schedules() {
    use aws_sdk_scheduler::types::{ActionAfterCompletion, FlexibleTimeWindow, FlexibleTimeWindowMode, ScheduleState, Target};

    let server = server("schedules").await;
    let (scheduler, sqs) = (aws_sdk_scheduler::Client::new(&server.config), aws_sdk_sqs::Client::new(&server.config));
    let url = sqs.create_queue().queue_name("runs").send().await.unwrap().queue_url.unwrap();
    let create = |group: &str, name: &str, expression: &str, queue: &str| {
        scheduler
            .create_schedule()
            .group_name(group)
            .name(name)
            .schedule_expression(expression)
            .schedule_expression_timezone("UTC")
            .flexible_time_window(FlexibleTimeWindow::builder().mode(FlexibleTimeWindowMode::Off).build().unwrap())
            .target(Target::builder().arn(format!("arn:aws:sqs:local:000000000000:{queue}")).role_arn("r").input(r#"{"at":"<aws.scheduler.scheduled-time>"}"#).build().unwrap())
            .action_after_completion(ActionAfterCompletion::Delete)
            .state(ScheduleState::Enabled)
    };
    assert!(create("shop", "daily", "cron(0 4 * * ? *)", "runs").send().await.unwrap_err().into_service_error().is_resource_not_found_exception());
    scheduler.create_schedule_group().name("shop").send().await.unwrap();
    assert!(scheduler.create_schedule_group().name("shop").send().await.unwrap_err().into_service_error().is_conflict_exception());
    create("shop", "daily", "cron(0 4 * * ? *)", "runs").send().await.unwrap();
    assert!(create("shop", "daily", "cron(0 4 * * ? *)", "runs").send().await.unwrap_err().into_service_error().is_conflict_exception());
    assert!(create("shop", "bad", "rate(1 day)", "runs").send().await.unwrap_err().into_service_error().is_validation_exception());
    assert!(create("shop", "bad", "cron(0 4 * * ? *)", "none").send().await.unwrap_err().into_service_error().is_validation_exception());

    // One whose time has passed runs at once, and is gone.
    create("shop", "once", "at(2026-01-02T03:04:05)", "runs").send().await.unwrap();
    let message = sqs.receive_message().queue_url(&url).wait_time_seconds(10).send().await.unwrap();
    assert_eq!(message.messages()[0].body(), Some(r#"{"at":"2026-01-02T03:04:05Z"}"#));
    let names = async |group: &str| scheduler.list_schedules().group_name(group).send().await.map(|l| l.schedules().iter().map(|s| s.name().unwrap().to_owned()).collect::<Vec<_>>());
    assert_eq!(names("shop").await.unwrap(), ["daily"]);
    assert_eq!(scheduler.get_schedule_group().name("shop").send().await.unwrap().name(), Some("shop"));

    scheduler.delete_schedule().group_name("shop").name("daily").send().await.unwrap();
    assert!(scheduler.delete_schedule().group_name("shop").name("daily").send().await.unwrap_err().into_service_error().is_resource_not_found_exception());
    scheduler.delete_schedule_group().name("shop").send().await.unwrap();
    assert!(names("shop").await.unwrap_err().into_service_error().is_resource_not_found_exception());
}
