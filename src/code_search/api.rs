//! A model behind the embeddings API of `OpenAI`, or behind another server
//! with the same API.
//!
//! The text of the code goes to that server, so nothing uses this unless
//! somebody names such a model.

use std::sync::OnceLock;
use std::time::Duration;

use serde::Deserialize;
use serde_json::json;

use super::Embed;
use crate::ir::EmbeddingModel;

/// The address of `OpenAI`.
pub(super) const OPENAI_URL: &str = "https://api.openai.com/v1";

/// `OpenAI` refuses a text of more than 8,192 tokens. Code has about three
/// bytes for each token, and this leaves room.
const MOST_TEXT_BYTES: usize = 16_000;
/// The texts of one request.
const MOST_TEXTS: usize = 64;
/// The bytes of one request. `OpenAI` refuses one of more than 300,000 tokens.
const MOST_REQUEST_BYTES: usize = 400_000;
/// The requests that wait for an answer at the same time. Most of the time of a
/// request is the way to the server and back.
const MOST_REQUESTS: usize = 4;
/// The bytes of an answer: 64 vectors of 3,072 numbers take 5 MB of JSON.
const MOST_ANSWER_BYTES: u64 = 64 << 20;
/// How often a request is sent when the server is busy.
const MOST_TRIES: u32 = 5;
/// The wait after the first try. It doubles each time.
const FIRST_WAIT: Duration = Duration::from_secs(1);
/// The longest wait that a server can ask for.
const LONGEST_WAIT: Duration = Duration::from_mins(1);

/// The width of each model of `OpenAI`, so that no request is needed for it.
const WIDTHS: [(&str, u32); 3] = [
    ("text-embedding-3-small", 1_536),
    ("text-embedding-3-large", 3_072),
    ("text-embedding-ada-002", 1_536),
];

/// A model behind an API.
pub(super) struct ApiModel {
    agent: ureq::Agent,
    url: String,
    key: Option<String>,
    /// Whether a request names the width. A server that knows only one refuses
    /// that, so it is for a width that the model does not have by itself. Empty
    /// until an answer shows it.
    asks_width: OnceLock<bool>,
    identity: EmbeddingModel,
    first_wait: Duration,
}

/// The answer of the API.
#[derive(Deserialize)]
struct Answer {
    data: Vec<Made>,
}

#[derive(Deserialize)]
struct Made {
    index: usize,
    embedding: Vec<f32>,
}

/// Refuses an address that is not one of a web server.
pub(super) fn check_url(url: &str) -> Result<(), String> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"));
    let host = rest
        .and_then(|rest| rest.split('/').next())
        .unwrap_or_default();
    if host.is_empty() || host.contains('@') || url.chars().any(|c| c.is_control() || c == ' ') {
        return Err("the address of an embedding server is http(s)://host[:port]/path".to_owned());
    }
    Ok(())
}

/// Whether nobody between here and the server can read a request.
fn is_private(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("http://") else {
        return true;
    };
    let host = rest.split('/').next().unwrap_or_default();
    let port = host.rsplit_once(':');
    let port = port.filter(|(_, port)| port.bytes().all(|digit| digit.is_ascii_digit()));
    let name = port.map_or(host, |(name, _)| name);
    matches!(name, "localhost" | "127.0.0.1" | "[::1]")
}

impl ApiModel {
    /// A model at `url`. Only for a model that [`WIDTHS`] does not have, and
    /// without `dimensions`, a request finds out how wide its vectors are.
    pub(super) fn new(
        provider: &str,
        url: &str,
        name: &str,
        dimensions: Option<u32>,
        key: Option<String>,
    ) -> Result<Self, String> {
        Self::waiting(provider, url, name, dimensions, key, FIRST_WAIT)
    }

    fn waiting(
        provider: &str,
        url: &str,
        name: &str,
        dimensions: Option<u32>,
        key: Option<String>,
        first_wait: Duration,
    ) -> Result<Self, String> {
        if key.is_some() && !is_private(url) {
            return Err("a key goes only to an https:// address or to this machine".to_owned());
        }
        let known = WIDTHS.iter().find(|(model, _)| *model == name);
        let known = known.map(|(_, width)| *width);
        let mut model = Self {
            agent: ureq::AgentBuilder::new()
                .timeout_connect(Duration::from_secs(15))
                .timeout(Duration::from_mins(2))
                // A server that sends the request on would get the code.
                .redirects(0)
                .build(),
            url: format!("{url}/embeddings"),
            key,
            asks_width: OnceLock::new(),
            identity: EmbeddingModel {
                provider: provider.to_owned(),
                name: name.to_owned(),
                version: env!("CARGO_PKG_VERSION").to_owned(),
                dim: 0,
                // The server does not say when it changes a model.
                content_hash: "unknown".to_owned(),
            },
            first_wait,
        };
        let own = match (known, dimensions) {
            (Some(width), _) => Some(width),
            (None, Some(_)) => None,
            (None, None) => {
                let width = model.send(&["probe"], false)?.first().map_or(0, Vec::len);
                Some(u32::try_from(width).map_err(|error| error.to_string())?)
            }
        };
        if let Some(own) = own {
            model.asks_width = OnceLock::from(dimensions.is_some_and(|asked| asked != own));
        }
        model.identity.dim = dimensions.or(own).unwrap_or_default();
        Ok(model)
    }

    /// The vectors of the texts of one request.
    fn request(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, String> {
        let width = self.identity.dim as usize;
        let wrong = |made: &[Vec<f32>]| made.iter().find(|one| one.len() != width).map(Vec::len);
        if self.asks_width.get().is_none() {
            let made = self.send(texts, false)?;
            let asks = wrong(&made).is_some();
            self.asks_width.get_or_init(|| asks);
            if !asks {
                return Ok(made);
            }
        }
        let made = self.send(texts, self.asks_width.get() == Some(&true))?;
        if let Some(has) = wrong(&made) {
            let problem = format!("a vector has {has} numbers and not {width}");
            return Err(self.wrong(&problem));
        }
        Ok(made)
    }

    fn send(&self, texts: &[&str], with_width: bool) -> Result<Vec<Vec<f32>>, String> {
        let mut body = json!({
            "model": self.identity.name,
            "input": texts,
            "encoding_format": "float",
        });
        if with_width {
            body["dimensions"] = json!(self.identity.dim);
        }
        let mut wait = self.first_wait;
        let mut tries = 1;
        loop {
            let mut request = self.agent.post(&self.url).set("User-Agent", "egregore");
            if let Some(key) = &self.key {
                request = request.set("Authorization", &format!("Bearer {key}"));
            }
            let problem = match request.send_json(&body) {
                Ok(answer) if answer.status() == 200 => return self.read(answer, texts.len()),
                Err(ureq::Error::Status(429 | 500..=599, answer)) => {
                    let asked = answer
                        .header("Retry-After")
                        .and_then(|wait| wait.parse().ok());
                    if let Some(seconds) = asked {
                        wait = Duration::from_secs(seconds).min(LONGEST_WAIT);
                    }
                    self.refused(answer)
                }
                Ok(answer) | Err(ureq::Error::Status(_, answer)) => {
                    return Err(self.refused(answer));
                }
                Err(ureq::Error::Transport(problem)) => {
                    format!("{} does not answer: {}", self.url, problem.kind())
                }
            };
            if tries == MOST_TRIES {
                return Err(problem);
            }
            tries += 1;
            std::thread::sleep(wait);
            wait = (wait * 2).min(LONGEST_WAIT);
        }
    }

    /// What the server says is wrong. Its text can repeat the code or a part
    /// of the key, so only its short code comes through.
    fn refused(&self, answer: ureq::Response) -> String {
        let status = answer.status();
        let said: Option<serde_json::Value> = answer.into_json().ok();
        let code = said
            .as_ref()
            .and_then(|said| said["error"]["code"].as_str());
        let code = code.filter(|code| {
            code.len() <= 64 && code.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        });
        let code = code.map_or_else(String::new, |code| format!(" ({code})"));
        format!("{} answers {status}{code}", self.url)
    }

    fn wrong(&self, what: &str) -> String {
        format!("{} gives a wrong answer: {what}", self.url)
    }

    fn read(&self, answer: ureq::Response, count: usize) -> Result<Vec<Vec<f32>>, String> {
        let body = std::io::Read::take(answer.into_reader(), MOST_ANSWER_BYTES);
        let answer: Answer = serde_json::from_reader(body)
            .map_err(|_| self.wrong("it is not the JSON of an embeddings API"))?;
        let mut made = vec![Vec::new(); count];
        for one in answer.data {
            let Some(place) = made.get_mut(one.index) else {
                return Err(self.wrong("it has a vector for a text that nobody sent"));
            };
            *place = one.embedding;
        }
        if made.iter().any(Vec::is_empty) {
            return Err(self.wrong("it has no vector for a text"));
        }
        Ok(made)
    }
}

/// The start of a text, at most as long as the API takes.
fn start_of(text: &str) -> &str {
    &text[..text.floor_char_boundary(MOST_TEXT_BYTES)]
}

impl Embed for ApiModel {
    fn embed(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, String> {
        let mut parts: Vec<Vec<&str>> = Vec::new();
        let mut bytes = 0;
        for text in texts {
            // The API refuses a text with nothing in it.
            let text = if text.is_empty() { " " } else { start_of(text) };
            match parts.last_mut() {
                Some(part)
                    if part.len() < MOST_TEXTS && bytes + text.len() <= MOST_REQUEST_BYTES =>
                {
                    part.push(text);
                    bytes += text.len();
                }
                _ => {
                    parts.push(vec![text]);
                    bytes = text.len();
                }
            }
        }
        let mut made = Vec::with_capacity(texts.len());
        for group in parts.chunks(MOST_REQUESTS) {
            let answers = std::thread::scope(|scope| {
                // Each thread starts before the first one is waited for.
                let mut work = Vec::with_capacity(group.len());
                work.extend(group.iter().map(|part| scope.spawn(|| self.request(part))));
                let answers = work.into_iter().map(|answer| {
                    let stopped = |_| Err("a thread of the model stopped".to_owned());
                    answer.join().unwrap_or_else(stopped)
                });
                answers.collect::<Result<Vec<_>, String>>()
            })?;
            made.extend(answers.into_iter().flatten());
        }
        Ok(made)
    }

    fn identity(&self) -> EmbeddingModel {
        self.identity.clone()
    }

    fn is_remote(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests;
