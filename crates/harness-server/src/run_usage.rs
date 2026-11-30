//! Cumulative generation usage. Missing provider usage is conservatively charged
//! as one token per serialized input/output UTF-8 byte (not a tokenizer).
use crate::engine::ChatMessage;
use serde_json::{Value, json};

#[derive(Clone, Copy, Default)]
struct Counts {
    prompt: u64,
    completion: u64,
    total: u64,
}

fn measured(value: &Value) -> Option<Counts> {
    let counter = |key| match value.get(key) {
        None => Some(None),
        Some(v) => v.as_u64().map(Some),
    };
    let prompt = counter("prompt_tokens")?;
    let completion = counter("completion_tokens")?;
    let total = match value.get("total_tokens") {
        Some(total) => total.as_u64()?,
        None => prompt?.saturating_add(completion?),
    };
    if total < prompt.unwrap_or(0).saturating_add(completion.unwrap_or(0)) {
        return None;
    }
    Some(Counts {
        prompt: prompt.unwrap_or(0),
        completion: completion.unwrap_or(0),
        total,
    })
}

#[derive(Default)]
struct ByteCount(u64);
impl std::io::Write for ByteCount {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(bytes.len() as u64);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct Attempt {
    input: u64,
    output: u64,
    measured: Option<Counts>,
}
impl Attempt {
    fn counts(&self) -> Counts {
        self.measured.unwrap_or(Counts {
            prompt: self.input,
            completion: self.output,
            total: self.input.saturating_add(self.output),
        })
    }
}

#[derive(Default)]
pub(super) struct Accounting {
    sum: Counts,
    measured_tokens: u64,
    estimated_tokens: u64,
    estimated: bool,
    attempts: u64,
    current: Option<Attempt>,
}

impl Accounting {
    /// Called inside the future which polls stream_chat, never during queueing.
    pub fn start(&mut self, model: &str, history: &[ChatMessage], tools: Option<&Value>) -> serde_json::Result<()> {
        debug_assert!(self.current.is_none());
        let mut bytes = ByteCount(128); // Request envelope and stream options.
        serde_json::to_writer(&mut bytes, &(model, history, tools))?;
        self.current = Some(Attempt {
            input: bytes.0,
            output: 0,
            measured: None,
        });
        Ok(())
    }
    pub fn output(&mut self, bytes: usize) {
        if let Some(a) = &mut self.current {
            a.output = a.output.saturating_add(bytes as u64);
        }
    }
    pub fn usage(&mut self, value: &Value) {
        if let Some(a) = &mut self.current {
            a.measured = measured(value);
        }
    }
    pub fn total(&self) -> u64 {
        self.sum.total.saturating_add(self.current.as_ref().map_or(0, |a| a.counts().total))
    }
    /// Taking the attempt makes retries/outer cleanup idempotent.
    pub fn reconcile(&mut self) {
        if let Some(a) = self.current.take() {
            let n = a.counts();
            self.sum.prompt = self.sum.prompt.saturating_add(n.prompt);
            self.sum.completion = self.sum.completion.saturating_add(n.completion);
            self.sum.total = self.sum.total.saturating_add(n.total);
            self.attempts = self.attempts.saturating_add(1);
            if a.measured.is_some() {
                self.measured_tokens = self.measured_tokens.saturating_add(n.total);
            } else {
                self.estimated = true;
                self.estimated_tokens = self.estimated_tokens.saturating_add(n.total);
            }
        }
    }
    pub fn estimated(&self) -> bool {
        self.estimated || self.current.as_ref().is_some_and(|a| a.measured.is_none())
    }
    pub fn snapshot(&self) -> Value {
        let current = self.current.as_ref().map(|a| a.counts()).unwrap_or_default();
        json!({
            "prompt_tokens": self.sum.prompt.saturating_add(current.prompt),
            "completion_tokens": self.sum.completion.saturating_add(current.completion),
            "total_tokens": self.total(), "estimated": self.estimated(),
            "estimated_tokens": self.estimated_tokens.saturating_add(if self.current.as_ref().is_some_and(|a| a.measured.is_none()) { current.total } else { 0 }),
            "measured_tokens": self.measured_tokens.saturating_add(if self.current.as_ref().is_some_and(|a| a.measured.is_some()) { current.total } else { 0 }),
            "attempts": self.attempts.saturating_add(u64::from(self.current.is_some())),
            "estimation_method": "serialized_utf8_bytes_1_token_per_byte"
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn measured_zero_invalid_and_saturating_counts() {
        assert_eq!(measured(&json!({"total_tokens":0})).unwrap().total, 0);
        for invalid in [
            json!({}),
            json!({"total_tokens":-1}),
            json!({"prompt_tokens":2}),
            json!({"total_tokens":0,"completion_tokens":"bad"}),
            json!({"total_tokens":0,"prompt_tokens":1}),
            json!({"total_tokens":2,"prompt_tokens":2,"completion_tokens":1}),
        ] {
            assert!(measured(&invalid).is_none());
        }
        assert_eq!(
            measured(&json!({"prompt_tokens":u64::MAX,"completion_tokens":2})).unwrap().total,
            u64::MAX
        );
        let mut a = Accounting::default();
        a.start("mock", &[], None).unwrap();
        a.output(20);
        a.usage(&json!({"total_tokens":0}));
        a.reconcile();
        a.reconcile();
        assert_eq!(a.total(), 0);
        assert!(!a.estimated());
        assert_eq!(a.snapshot()["attempts"], 1);
        a.start("mock", &[], None).unwrap();
        a.output(20);
        a.reconcile();
        assert!(a.total() >= 148);
        assert!(a.estimated());
        a.start("mock", &[], None).unwrap();
        a.usage(&json!({"total_tokens":u64::MAX}));
        a.reconcile();
        assert_eq!(a.total(), u64::MAX);
    }
}
