use serde_json::Value;

#[derive(Default)]
pub(crate) struct Redactor(Vec<String>);

impl Redactor {
    pub(crate) fn new(mut secrets: Vec<String>) -> Self {
        secrets.retain(|secret| !secret.is_empty());
        secrets.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
        Self(secrets)
    }

    pub(crate) fn text(&self, text: &str) -> String {
        self.stream(&mut text.to_owned(), true)
    }

    // Hold back a suffix that could become a credential in the next delta.
    pub(crate) fn stream(&self, pending: &mut String, flush: bool) -> String {
        if self.0.is_empty() {
            return std::mem::take(pending);
        }
        let mut output = String::new();
        let mut offset = 0;
        while offset < pending.len() {
            let rest = &pending[offset..];
            if let Some(secret) = self
                .0
                .iter()
                .find(|secret| rest.starts_with(secret.as_str()))
            {
                output.push_str("[REDACTED]");
                offset += secret.len();
            } else if !flush && self.0.iter().any(|secret| secret.starts_with(rest)) {
                break;
            } else {
                let character = rest.chars().next().expect("nonempty");
                output.push(character);
                offset += character.len_utf8();
            }
        }
        pending.drain(..offset);
        output
    }

    pub(crate) fn value(&self, value: &mut Value) {
        match value {
            Value::String(text) => *text = self.text(text),
            Value::Array(items) => items.iter_mut().for_each(|item| self.value(item)),
            Value::Object(entries) => {
                *entries = std::mem::take(entries)
                    .into_iter()
                    .map(|(key, mut value)| {
                        self.value(&mut value);
                        (self.text(&key), value)
                    })
                    .collect();
            }
            _ => {}
        }
    }
}
