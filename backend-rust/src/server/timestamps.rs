//! Public timestamps: UTC with milliseconds, like `Date.prototype.toISOString`.

use super::validation::to_iso;
use chrono::{DateTime, Utc};
use serde_json::Value;

pub fn now() -> String {
    to_iso(Utc::now())
}

/// Rewrites timestamps that PostgreSQL put into JSON from `timestamp` columns
/// (`2026-01-02T03:04:05.678901`, no zone) in every object of the value.
pub fn publish(mut value: Value, fields: &[&str]) -> Value {
    rewrite(&mut value, fields);
    value
}

fn rewrite(value: &mut Value, fields: &[&str]) {
    match value {
        Value::Array(items) => items.iter_mut().for_each(|item| rewrite(item, fields)),
        Value::Object(object) => {
            for (key, item) in object {
                match item {
                    Value::String(text) if fields.contains(&key.as_str()) => {
                        if let Some(published) = from_database(text) {
                            *text = published;
                        }
                    }
                    item => rewrite(item, fields),
                }
            }
        }
        _ => {}
    }
}

fn from_database(value: &str) -> Option<String> {
    Some(to_iso(parse(value)?))
}

/// Reads a timestamp that PostgreSQL put into JSON from a `timestamp` column.
pub fn parse(value: &str) -> Option<DateTime<Utc>> {
    format!("{value}Z").parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn database_timestamps_become_utc_milliseconds() {
        let published = publish(
            json!([{
                "name": "2026-01-02T03:04:05",
                "createdAt": "2026-01-02T03:04:05.678901",
                "expiresAt": null,
                "nested": {"updatedAt": "2026-01-02T03:04:05"}
            }]),
            &["createdAt", "updatedAt", "expiresAt"],
        );
        assert_eq!(
            published,
            json!([{
                "name": "2026-01-02T03:04:05",
                "createdAt": "2026-01-02T03:04:05.678Z",
                "expiresAt": null,
                "nested": {"updatedAt": "2026-01-02T03:04:05.000Z"}
            }])
        );
        assert_eq!(now().len(), "2026-01-02T03:04:05.678Z".len());
    }
}
