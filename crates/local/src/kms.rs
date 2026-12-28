//! KMS: what forkrail encrypts itself before keeping it (drains' and webhooks' secrets). Every key
//! alias is there, and all are the server's one key; what a value was sealed under and for is part
//! of the seal, so it opens as nothing else.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::{Value, json};

use crate::http::{Refusal, base64, unbase64};
use crate::store::Store;

const MAX_PLAIN: usize = 4096;

pub async fn answer(store: &Arc<Store>, operation: &str, input: Value) -> Result<Value, Refusal> {
    let key = input["KeyId"].as_str().map(alias).ok_or_else(|| Refusal::new("ValidationException", "a key is needed"))?;
    let arn = format!("arn:aws:kms:local:000000000000:{key}");
    let bytes = |field: &str| input[field].as_str().and_then(unbase64).ok_or_else(|| Refusal::new("ValidationException", format!("{field} is needed")));
    match operation {
        "Encrypt" => {
            let plain = bytes("Plaintext")?;
            if plain.len() > MAX_PLAIN {
                return Err(Refusal::new("ValidationException", "at most 4096 bytes can be encrypted"));
            }
            Ok(json!({"CiphertextBlob": base64(&store.seal.seal(&place(key, &input), &plain)), "KeyId": arn, "EncryptionAlgorithm": "SYMMETRIC_DEFAULT"}))
        }
        "Decrypt" => {
            let plain = store.seal.open_sealed(&place(key, &input), &bytes("CiphertextBlob")?).ok_or_else(|| Refusal::new("InvalidCiphertextException", ""))?;
            Ok(json!({"Plaintext": base64(&plain), "KeyId": arn, "EncryptionAlgorithm": "SYMMETRIC_DEFAULT"}))
        }
        "DescribeKey" => Ok(json!({"KeyMetadata": {"KeyId": key, "Arn": arn, "Enabled": true, "KeyState": "Enabled", "KeyUsage": "ENCRYPT_DECRYPT"}})),
        _ => Err(Refusal::new("UnknownOperationException", format!("a server's keys have no {operation}"))),
    }
}

/// `alias/forkrail-env`, by itself or at the end of an ARN.
fn alias(key: &str) -> &str {
    key.rsplit_once(":alias/").map_or(key, |(_, name)| &key[key.len() - name.len() - "alias/".len()..])
}

/// The key and what the value is for, whatever order the context came in.
fn place(key: &str, input: &Value) -> String {
    let context: BTreeMap<_, _> = input["EncryptionContext"].as_object().into_iter().flatten().collect();
    format!("kms:{key}:{}", json!(context))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_is_the_same_by_its_alias_and_its_arn() {
        assert_eq!(alias("alias/forkrail-env"), "alias/forkrail-env");
        assert_eq!(alias("arn:aws:kms:local:000000000000:alias/forkrail-env"), "alias/forkrail-env");
        assert_eq!(place("k", &json!({"EncryptionContext": {"b": "1", "a": "2"}})), place("k", &json!({"EncryptionContext": {"a": "2", "b": "1"}})));
        assert_ne!(place("k", &json!({"EncryptionContext": {"a": "1"}})), place("k", &json!({})));
    }
}
