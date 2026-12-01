use serde::Deserialize;
use serde_json::Value;

use super::HarnessResult;

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Mode {
    Exact,
    Ordered,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Events {
    pub mode: Mode,
    pub sequence: Vec<Value>,
}

pub(super) fn matches(actual: &Value, expected: &Value) -> bool {
    match (actual, expected) {
        (_, Value::Object(fields))
            if fields.len() == 1 && fields.get("$any") == Some(&Value::Bool(true)) =>
        {
            true
        }
        (Value::String(actual), Value::Object(fields))
            if fields.len() == 1 && fields.get("$nonempty") == Some(&Value::Bool(true)) =>
        {
            !actual.is_empty()
        }
        (Value::Array(actual), Value::Object(fields))
            if fields.len() == 1 && fields.get("$nonempty") == Some(&Value::Bool(true)) =>
        {
            !actual.is_empty()
        }
        (Value::String(actual), Value::Object(fields))
            if fields.len() == 1 && fields.contains_key("$starts_with") =>
        {
            actual.starts_with(fields["$starts_with"].as_str().expect("validated prefix"))
        }
        (Value::String(actual), Value::Object(fields))
            if fields.len() == 1 && fields.contains_key("$excludes") =>
        {
            fields["$excludes"]
                .as_array()
                .expect("validated exclusion list")
                .iter()
                .all(|word| !actual.contains(word.as_str().expect("validated exclusion")))
        }
        (_, Value::Object(fields)) if fields.len() == 1 && fields.contains_key("$not") => {
            !matches(actual, &fields["$not"])
        }
        (Value::Object(actual), Value::Object(expected)) => expected
            .iter()
            .all(|(key, pattern)| actual.get(key).is_some_and(|value| matches(value, pattern))),
        (Value::Array(actual), Value::Array(expected)) => {
            actual.len() == expected.len()
                && actual
                    .iter()
                    .zip(expected)
                    .all(|(value, pattern)| matches(value, pattern))
        }
        (Value::Number(actual), Value::Number(expected)) => {
            actual == expected
                || ((actual.is_f64() || expected.is_f64()) && actual.as_f64() == expected.as_f64())
        }
        _ => actual == expected,
    }
}

pub(super) fn validate(value: &Value) -> HarnessResult<()> {
    match value {
        Value::Array(items) => items.iter().try_for_each(validate),
        Value::Object(fields) => {
            if let Some((key, argument)) = fields.iter().find(|(key, _)| key.starts_with('$')) {
                let valid = fields.len() == 1
                    && match key.as_str() {
                        "$any" | "$nonempty" => *argument == true,
                        "$starts_with" => argument.is_string(),
                        "$excludes" => argument
                            .as_array()
                            .is_some_and(|terms| terms.iter().all(Value::is_string)),
                        "$not" => {
                            validate(argument)?;
                            true
                        }
                        _ => false,
                    };
                if !valid {
                    return Err(format!("invalid pattern {value}"));
                }
                Ok(())
            } else {
                fields.values().try_for_each(validate)
            }
        }
        _ => Ok(()),
    }
}

fn token(pattern: &Value) -> (&Value, bool) {
    match pattern.as_object() {
        Some(fields) if fields.len() == 1 && fields.contains_key("$one_or_more") => {
            (&fields["$one_or_more"], true)
        }
        _ => (pattern, false),
    }
}

pub(super) fn validate_sequence(sequence: &[Value]) -> HarnessResult<()> {
    for (index, entry) in sequence.iter().enumerate() {
        let (pattern, repeat) = token(entry);
        if pattern.is_null() && (repeat || index + 1 != sequence.len()) {
            return Err("EOF must be a single final null token".into());
        }
        validate(pattern)?;
    }
    Ok(())
}

pub(super) fn sequences_match(actual: &[Value], expected: &[Value], mode: &Mode) -> bool {
    match mode {
        Mode::Exact => {
            let mut reachable = vec![false; actual.len() + 1];
            reachable[0] = true;
            for entry in expected {
                let (pattern, repeat) = token(entry);
                let mut next = vec![false; reachable.len()];
                for (index, value) in actual.iter().enumerate() {
                    next[index + 1] =
                        (reachable[index] || (repeat && next[index])) && matches(value, pattern);
                }
                reachable = next;
            }
            reachable[actual.len()]
        }
        Mode::Ordered => {
            let (actual, expected) = if expected.last().is_some_and(Value::is_null) {
                if !actual.last().is_some_and(Value::is_null) {
                    return false;
                }
                let actual = &actual[..actual.len() - 1];
                let expected = &expected[..expected.len() - 1];
                if let Some(terminal) = expected.last() {
                    if !actual
                        .last()
                        .is_some_and(|value| matches(value, token(terminal).0))
                    {
                        return false;
                    }
                    (&actual[..actual.len() - 1], &expected[..expected.len() - 1])
                } else {
                    (actual, expected)
                }
            } else {
                (actual, expected)
            };
            let mut candidates = actual.iter().filter(|value| !value.is_null());
            expected
                .iter()
                .all(|entry| candidates.any(|value| matches(value, token(entry).0)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn matches_record_fields_without_requiring_incidental_values() {
        let event = json!({"id": "dynamic-id", "state": {"Paused": {"reason": "Background"}}});
        assert!(matches(
            &event,
            &json!({"state": {"Paused": {"reason": "Background"}}}),
        ));
        assert!(!matches(
            &event,
            &json!({"state": {"Paused": {"reason": "Preempted"}}}),
        ));
    }

    #[test]
    fn repeated_exact_event_does_not_consume_required_next_event() {
        let actual = [json!("Delta"), json!("Delta"), json!("Delta"), Value::Null];
        let expected = [
            json!({"$one_or_more": "Delta"}),
            json!("Delta"),
            Value::Null,
        ];
        assert!(sequences_match(&actual, &expected, &Mode::Exact));
        assert!(!sequences_match(&actual[2..], &expected, &Mode::Exact));
    }

    #[test]
    fn ordered_match_requires_the_expected_event_immediately_before_eof() {
        let expected = [json!("Started"), json!("Finished"), Value::Null];
        let actual = [
            json!("Started"),
            json!("Delta"),
            json!("Finished"),
            Value::Null,
        ];
        assert!(sequences_match(&actual, &expected, &Mode::Ordered));
        let late_delta = [
            json!("Started"),
            json!("Finished"),
            json!("Delta"),
            Value::Null,
        ];
        assert!(!sequences_match(&late_delta, &expected, &Mode::Ordered));
    }
}
