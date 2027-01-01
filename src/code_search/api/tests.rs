use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

use serde_json::Value;

use super::*;

/// What one request said: its headers and its body.
type Seen = Arc<Mutex<Vec<(String, Value)>>>;

/// A server that gives the answers of `answer`, one for each request.
fn server(answer: impl Fn(usize, &Value) -> (u16, String) + Send + 'static) -> (String, Seen) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a port");
    let url = format!("http://{}/v1", listener.local_addr().expect("its address"));
    let seen = Seen::default();
    let keep = Arc::clone(&seen);
    std::thread::spawn(move || {
        for (number, stream) in listener.incoming().enumerate() {
            let mut stream = BufReader::new(stream.expect("a connection"));
            let (mut head, mut length) = (String::new(), 0);
            loop {
                let mut line = String::new();
                stream.read_line(&mut line).expect("a header");
                let lower = line.to_ascii_lowercase();
                if let Some(given) = lower.strip_prefix("content-length:") {
                    length = given.trim().parse().expect("a length");
                }
                if line.trim().is_empty() {
                    break;
                }
                head.push_str(&line);
            }
            let mut body = vec![0; length];
            stream.read_exact(&mut body).expect("a body");
            let body: Value = serde_json::from_slice(&body).expect("JSON");
            let (status, text) = answer(number, &body);
            keep.lock().expect("the list").push((head, body));
            let length = text.len();
            write!(
                stream.get_mut(),
                "HTTP/1.1 {status} X\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{text}"
            )
            .expect("an answer");
        }
    });
    (url, seen)
}

/// One vector for each text: its length and its place. The last text comes
/// first.
fn vectors(body: &Value, width: usize) -> (u16, String) {
    let texts = body["input"].as_array().expect("texts");
    let width = body["dimensions"]
        .as_u64()
        .map_or(width, |asked| usize::try_from(asked).expect("a width"));
    let made = texts.iter().enumerate().rev().map(|(index, text)| {
        let mut vector = vec![1.0; width];
        let length = text.as_str().expect("a text").len();
        vector[0] = f64::from(u32::try_from(length).expect("a short text"));
        json!({ "index": index, "embedding": vector })
    });
    (200, json!({ "data": made.collect::<Vec<_>>() }).to_string())
}

fn model(url: &str, name: &str, width: Option<u32>, key: Option<&str>) -> Result<ApiModel, String> {
    let key = key.map(str::to_owned);
    ApiModel::waiting("openai", url, name, width, key, Duration::from_millis(1))
}

#[test]
fn a_known_model_needs_no_request_to_load() {
    let (url, seen) = server(|_, body| vectors(body, 1_536));
    let model = model(&url, "text-embedding-3-small", None, Some("secret")).expect("a model");
    assert_eq!(model.identity().dim, 1_536);
    assert!(seen.lock().expect("the list").is_empty());

    let made = model.embed(&["four", "", "a"]).expect("vectors");
    let lengths: Vec<f32> = made.iter().map(|vector| vector[0]).collect();
    assert_eq!(lengths, [4.0, 1.0, 1.0], "in the order of the texts");
    let seen = seen.lock().expect("the list").clone();
    assert!(
        seen[0].0.contains("Authorization: Bearer secret"),
        "{}",
        seen[0].0
    );
    assert!(
        seen[0].0.starts_with("POST /v1/embeddings "),
        "{}",
        seen[0].0
    );
    assert_eq!(seen[0].1["model"], "text-embedding-3-small");
    assert!(seen[0].1.get("dimensions").is_none());
}

#[test]
fn the_width_is_asked_for_only_when_it_is_not_that_of_the_model() {
    let (url, seen) = server(|_, body| vectors(body, 6));
    let own = model(&url, "other", None, None).expect("a model");
    assert_eq!(own.identity().dim, 6);
    let same = model(&url, "other", Some(6), None).expect("the model of a store");
    same.embed(&["a"]).expect("a vector");
    let less = model(&url, "other", Some(3), None).expect("fewer numbers");
    assert_eq!(less.embed(&["a"]).expect("a vector")[0].len(), 3);
    let asked: Vec<Value> = seen
        .lock()
        .expect("the list")
        .iter()
        .map(|(_, body)| body["dimensions"].clone())
        .collect();
    assert_eq!(
        asked,
        // The probe of the first, the text of the second, and the third, which
        // first sees that the width is not that of the model.
        [Value::Null, Value::Null, Value::Null, json!(3)]
    );
}

#[test]
fn a_request_stays_in_the_limits_of_the_api() {
    let (url, seen) = server(|_, body| vectors(body, 4));
    let model = model(&url, "other", Some(4), None).expect("a model");
    let long = "é".repeat(MOST_TEXT_BYTES);
    let texts: Vec<&str> = std::iter::repeat_n(long.as_str(), 30)
        .chain(std::iter::repeat_n("a", 100))
        .collect();
    assert_eq!(model.embed(&texts).expect("vectors").len(), 130);
    for (_, body) in seen.lock().expect("the list").iter() {
        let texts = body["input"].as_array().expect("texts");
        let bytes = |text: &Value| text.as_str().expect("a text").len();
        assert!(texts.len() <= MOST_TEXTS);
        assert!(texts.iter().all(|text| bytes(text) <= MOST_TEXT_BYTES));
        assert!(texts.iter().map(bytes).sum::<usize>() <= MOST_REQUEST_BYTES);
    }
}

#[test]
fn a_busy_server_is_asked_again_and_a_refusal_is_not() {
    let (url, seen) = server(|number, body| match number {
        0 | 3 => vectors(body, 4),
        1 => (429, "{}".to_owned()),
        2 => (503, "<html>".to_owned()),
        _ => (
            401,
            json!({ "error": { "code": "invalid_api_key", "message": "sk-12 is wrong" } })
                .to_string(),
        ),
    });
    let model = model(&url, "other", None, Some("sk-1234")).expect("a model");
    assert_eq!(model.embed(&["a"]).expect("the third try").len(), 1);
    let problem = model.embed(&["a"]).expect_err("a refusal");
    assert!(problem.contains("401 (invalid_api_key)"), "{problem}");
    assert!(!problem.contains("sk-"), "{problem}");
    assert_eq!(seen.lock().expect("the list").len(), 5);
}

#[test]
fn a_server_that_stays_busy_is_an_error() {
    let (url, seen) = server(|_, _| (500, String::new()));
    let problem = model(&url, "other", None, None).err().expect("an error");
    assert!(problem.contains("500"), "{problem}");
    assert_eq!(seen.lock().expect("the list").len(), MOST_TRIES as usize);
}

#[test]
fn a_wrong_answer_is_an_error() {
    for answer in [
        "[]",
        r#"{"data":[]}"#,
        r#"{"data":[{"index":7,"embedding":[1.0]}]}"#,
        r#"{"data":[{"index":0,"embedding":[1.0,2.0]}]}"#,
    ] {
        let (url, _) = server(move |number, body| match number {
            0 => vectors(body, 4),
            _ => (200, answer.to_owned()),
        });
        let model = model(&url, "other", None, None).expect("a model");
        assert!(model.embed(&["a"]).is_err(), "{answer}");
    }
}

#[test]
fn a_key_never_goes_over_an_open_line() {
    let open = model(
        "http://example.com/v1",
        "text-embedding-3-small",
        None,
        Some("k"),
    );
    assert!(open.err().is_some_and(|problem| problem.contains("https")));
    assert!(
        model(
            "http://example.com/v1",
            "text-embedding-3-small",
            None,
            None
        )
        .is_ok()
    );
    assert!(
        model(
            "https://example.com",
            "text-embedding-3-small",
            None,
            Some("k")
        )
        .is_ok()
    );
    for wrong in [
        "",
        "ftp://a",
        "https://",
        "https://user:key@host",
        "http://a b",
    ] {
        assert!(check_url(wrong).is_err(), "{wrong:?}");
    }
}

#[test]
fn requests_that_wait_together_keep_the_order_of_the_texts() {
    let (url, seen) = server(|_, body| vectors(body, 4));
    let model = model(&url, "other", Some(4), None).expect("a model");
    let texts: Vec<String> = (1..=600).map(|length| "a".repeat(length)).collect();
    let texts: Vec<&str> = texts.iter().map(String::as_str).collect();
    let made = model.embed(&texts).expect("vectors");
    let lengths: Vec<f32> = made.iter().map(|vector| vector[0]).collect();
    assert_eq!(lengths, (1..=600_u16).map(f32::from).collect::<Vec<_>>());
    assert_eq!(
        seen.lock().expect("the list").len(),
        600_usize.div_ceil(MOST_TEXTS)
    );
}
