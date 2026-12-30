//! Whether what one side declares it sends can be what the other declares it takes, on the schema
//! subset the graph enforces. It reports only what is certainly a mismatch: a side that declares
//! nothing about something is not held against it, and the payload is still checked at run time.

use serde_json::{Map, Value};

fn types(schema: &Map<String, Value>) -> Vec<&str> {
    match schema.get("type") {
        Some(Value::Array(all)) => all.iter().filter_map(Value::as_str).collect(),
        Some(one) => one.as_str().into_iter().collect(),
        None => Vec::new(),
    }
}

fn required(schema: &Map<String, Value>) -> impl Iterator<Item = &str> {
    let names = schema.get("required").and_then(Value::as_array);
    names.into_iter().flatten().filter_map(Value::as_str)
}

/// Why something that fits `sent` may not fit `taken`, at `path` (`$` for the payload).
pub fn fits(sent: &Value, taken: &Value, path: &str) -> Result<(), String> {
    let (Some(sent), Some(taken)) = (sent.as_object(), taken.as_object()) else {
        return Ok(());
    };
    let (from, to) = (types(sent), types(taken));
    if !to.is_empty() {
        let fits = |t: &&str| to.contains(t) || *t == "integer" && to.contains(&"number");
        if let Some(t) = from.iter().find(|t| !fits(t)) {
            return Err(format!("{path}: may be {t}, not {}", to.join(" or ")));
        }
    }
    if let (Some(from), Some(to)) = (
        sent.get("enum").and_then(Value::as_array),
        taken.get("enum").and_then(Value::as_array),
    ) && let Some(value) = from.iter().find(|v| !to.contains(v))
    {
        return Err(format!("{path}: may be {value}, which is not allowed"));
    }
    let properties = sent.get("properties").and_then(Value::as_object);
    let wanted = taken.get("properties").and_then(Value::as_object);
    // A sender that says nothing about its members is not held to the receiver's.
    if properties.is_some() || sent.contains_key("required") {
        let always: Vec<&str> = required(sent).collect();
        if let Some(name) = required(taken).find(|name| !always.contains(name)) {
            return Err(format!("{path}.{name}: is needed and not always there"));
        }
    }
    for (name, schema) in properties.into_iter().flatten() {
        match wanted.and_then(|w| w.get(name)) {
            Some(want) => fits(schema, want, &format!("{path}.{name}"))?,
            None if taken.get("additionalProperties") == Some(&Value::Bool(false)) => {
                return Err(format!("{path}.{name}: is not allowed"));
            }
            None => {}
        }
    }
    if let (Some(from), Some(to)) = (sent.get("items"), taken.get("items")) {
        fits(from, to, &format!("{path}[]"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn only_a_certain_mismatch_is_reported() {
        let part = json!({"type": "object", "required": ["n"],
                          "properties": {"n": {"type": "integer"}, "tag": {"type": "string"}}});
        let ok = |sent: Value, taken: &Value| fits(&sent, taken, "$").expect("fits");
        let no = |sent: Value, taken: &Value| fits(&sent, taken, "$").expect_err("does not fit");
        ok(part.clone(), &part);
        ok(json!({"type": "object"}), &part);
        ok(part.clone(), &json!({"type": "object"}));
        ok(json!({"type": "integer"}), &json!({"type": "number"}));
        assert_eq!(
            no(json!({"type": "number"}), &json!({"type": "integer"})),
            "$: may be number, not integer"
        );
        assert_eq!(
            no(
                json!({"type": "object", "properties": {"n": {"type": "integer"}}}),
                &part
            ),
            "$.n: is needed and not always there"
        );
        assert_eq!(
            no(
                json!({"type": "object", "required": ["n"], "properties": {"n": {"type": "string"}}}),
                &part
            ),
            "$.n: may be string, not integer"
        );
        let closed = json!({"type": "object", "additionalProperties": false, "properties": {}});
        assert_eq!(no(part.clone(), &closed), "$.n: is not allowed");
        no(json!({"enum": ["a", "c"]}), &json!({"enum": ["a", "b"]}));
        no(
            json!({"type": "array", "items": {"type": "string"}}),
            &json!({"type": "array", "items": {"type": "boolean"}}),
        );
    }
}
