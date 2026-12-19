use crate::config::Price;
use serde_json::Value;

#[derive(Default, Debug, Clone, Copy, PartialEq)]
pub struct Usage {
    pub input: i64,
    pub output: i64,
    pub read: i64,
    pub write: i64,
}
pub fn micros(usd: f64) -> i64 {
    (usd * 1_000_000.).round().clamp(0., 1e15) as i64
}
pub fn dollars(value: i64) -> f64 {
    value as f64 / 1_000_000.
}

impl Usage {
    pub fn cost(&self, p: Price, seconds: u32, multiplier: f64) -> i64 {
        micros(
            (self.input as f64 * p.input_cost_per_token
                + self.output as f64 * p.output_cost_per_token
                + self.read as f64
                    * p.cache_read_input_token_cost
                        .unwrap_or(p.input_cost_per_token)
                + self.write as f64
                    * p.cache_creation_input_token_cost
                        .unwrap_or(p.input_cost_per_token)
                + p.per_request
                + seconds as f64 * p.per_second)
                * multiplier,
        )
    }
    pub fn observe(&mut self, event: &Value) {
        // Events are cumulative; Claude splits prompt counters and output across two events.
        let Some(u) = [
            event.get("usage"),
            event.pointer("/message/usage"),
            event.pointer("/response/usage"),
            event.get("usageMetadata"),
        ]
        .into_iter()
        .flatten()
        .find(|v| v.is_object()) else {
            return;
        };
        let get = |path: &str| {
            u.pointer(path)
                .and_then(Value::as_i64)
                .unwrap_or_default()
                .clamp(0, 1_000_000_000)
        };
        let cached = get("/prompt_tokens_details/cached_tokens")
            .max(get("/input_tokens_details/cached_tokens"))
            .max(get("/cachedContentTokenCount"));
        self.read = self.read.max(cached).max(get("/cache_read_input_tokens"));
        self.write = self.write.max(get("/cache_creation_input_tokens"));
        self.input = self.input.max(
            get("/input_tokens")
                .max(get("/prompt_tokens"))
                .max(get("/promptTokenCount"))
                - cached,
        );
        self.output = self
            .output
            .max(get("/output_tokens"))
            .max(get("/completion_tokens"))
            .max(get("/candidatesTokenCount") + get("/thoughtsTokenCount"));
    }
}

#[derive(Default)]
pub struct Sse {
    line: Vec<u8>,
    skip: bool,
    pub usage: Usage,
}
impl Sse {
    pub fn feed(&mut self, chunk: &[u8]) {
        for line in chunk.split_inclusive(|b| *b == b'\n') {
            if self.line.len() + line.len() > 1024 * 1024 {
                self.skip = true;
            }
            if !self.skip {
                self.line.extend_from_slice(line);
            }
            if line.ends_with(b"\n") {
                if !self.skip
                    && let Some(data) = self.line.strip_prefix(b"data:")
                    && let Ok(event) = serde_json::from_slice(data)
                {
                    self.usage.observe(&event);
                }
                self.skip = false;
                self.line.clear();
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn counts_are_cumulative() {
        let mut s = Sse::default();
        for byte in b"data: {\"message\":{\"usage\":{\"input_tokens\":12,\"cache_read_input_tokens\":3}}}\r\n\ndata: {\"usage\":{\"output_tokens\":4}}\n\ndata: {\"usage\":{\"output_tokens\":5}}\n\n"{
            s.feed(&[*byte]);
        }
        assert_eq!(
            s.usage,
            Usage {
                input: 12,
                read: 3,
                output: 5,
                write: 0
            }
        );
    }
    #[test]
    fn cached_not_double_counted() {
        let mut u = Usage::default();
        u.observe(&json!({"response":{"usage":{"input_tokens":100,"input_tokens_details":{"cached_tokens":25},"output_tokens":6}}}));
        assert_eq!(
            u.cost(
                Price {
                    input_cost_per_token: 1e-6,
                    cache_read_input_token_cost: Some(0.0),
                    output_cost_per_token: 5e-6,
                    ..Default::default()
                },
                0,
                2.
            ),
            210
        );
        let mut g = Usage::default();
        g.observe(&json!({"usageMetadata":{"promptTokenCount":100,"cachedContentTokenCount":25,"candidatesTokenCount":4,"thoughtsTokenCount":2}}));
        assert_eq!(u, g);
    }
}
