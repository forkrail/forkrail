//! STS's one question that forkrail asks: whose key this is.

use hyper::Response;
use hyper::header::HeaderValue;

use crate::http::{Answer, Ask, Refusal};

pub fn answer(ask: &Ask, body: &[u8]) -> Result<Response<Answer>, Refusal> {
    if !body.split(|b| *b == b'&').any(|pair| pair == b"Action=GetCallerIdentity") {
        return Err(Refusal::new("InvalidAction", "a server's keys can only be asked whose they are"));
    }
    let part = format!("{:?}", ask.part).to_lowercase();
    let mut response = Response::new(Answer::of(format!(
        "<GetCallerIdentityResponse xmlns=\"https://sts.amazonaws.com/doc/2011-06-15/\"><GetCallerIdentityResult><Arn>arn:aws:iam::000000000000:user/{part}</Arn><UserId>{part}</UserId><Account>000000000000</Account></GetCallerIdentityResult></GetCallerIdentityResponse>"
    )));
    response.headers_mut().insert("content-type", HeaderValue::from_static("text/xml"));
    Ok(response)
}
