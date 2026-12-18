//! Stable legacy row maps and the opt-in typed JSON row envelope.

use std::collections::BTreeMap;
use std::fmt;
use std::marker::PhantomData;

use serde::de::{self, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

use super::{ManagedRow, ManagedValue};

const FORMAT: &str = "managed-json-v1";
const FIELD_TAG: &str = "gaman::managed-json-v1";

#[cfg(test)]
#[path = "tests/wire.rs"]
mod tests;

#[derive(Serialize)]
struct TypedRowRef<'a> {
    format: &'static str,
    values: BTreeMap<&'a str, &'a Value>,
    json: BTreeMap<&'a str, &'a str>,
}

impl Serialize for ManagedRow {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self
            .values
            .values()
            .all(|value| value.as_legacy().is_some())
        {
            return self.values.serialize(serializer);
        }
        let mut values = BTreeMap::new();
        let mut json = BTreeMap::new();
        for (column, value) in &self.values {
            if let Some(document) = value.json_text() {
                json.insert(column.as_str(), document);
            } else if let Some(value) = value.as_legacy() {
                values.insert(column.as_str(), value);
            }
        }
        [TypedRowRef {
            format: FORMAT,
            values,
            json,
        }]
        .serialize(serializer)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TypedRow {
    format: String,
    #[serde(deserialize_with = "unique_columns")]
    values: BTreeMap<String, Value>,
    #[serde(deserialize_with = "unique_columns")]
    json: BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RowInput {
    Legacy(BTreeMap<String, Value>),
    Typed([TypedRow; 1]),
}

impl<'de> Deserialize<'de> for ManagedRow {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let (legacy, json) = match RowInput::deserialize(deserializer)? {
            RowInput::Legacy(legacy) => (legacy, BTreeMap::new()),
            RowInput::Typed([typed]) if typed.format == FORMAT && !typed.json.is_empty() => {
                (typed.values, typed.json)
            }
            RowInput::Typed(_) => return Err(de::Error::custom("invalid managed JSON row format")),
        };
        let mut values: BTreeMap<_, _> = legacy
            .into_iter()
            .map(|(name, value)| (name, ManagedValue::from(value)))
            .collect();
        for (name, document) in json {
            let value = ManagedValue::from_json_text(document).map_err(|cause| {
                de::Error::custom(format!(
                    "invalid JSON document for managed column '{name}': {cause}"
                ))
            })?;
            if values.insert(name.clone(), value).is_some() {
                return Err(de::Error::custom(format!(
                    "duplicate managed column '{name}'"
                )));
            }
        }
        Ok(Self { values })
    }
}

/// A typed envelope must not discard repeated columns while decoding.
fn unique_columns<'de, D, T>(deserializer: D) -> Result<BTreeMap<String, T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct UniqueColumns<T>(PhantomData<T>);

    impl<'de, T: Deserialize<'de>> Visitor<'de> for UniqueColumns<T> {
        type Value = BTreeMap<String, T>;

        fn expecting(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
            fmt.write_str("a map with unique column names")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut values = BTreeMap::new();
            while let Some((name, value)) = map.next_entry::<String, T>()? {
                if values.insert(name.clone(), value).is_some() {
                    return Err(de::Error::custom(format!(
                        "duplicate managed column '{name}'"
                    )));
                }
            }
            Ok(values)
        }
    }

    deserializer.deserialize_map(UniqueColumns(PhantomData))
}

impl Serialize for ManagedValue {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.as_legacy() {
            Some(value) => value.serialize(serializer),
            None => serializer.serialize_newtype_variant(
                "ManagedValue",
                1,
                FIELD_TAG,
                &self.json_text(),
            ),
        }
    }
}

/// The validation pass retains Serde variant tags. Looking only at a JSON map here
/// would reinterpret real user documents containing a field named like the tag.
pub(super) fn from_record(tags: serde_yaml::Value, value: Value) -> Result<ManagedRow, String> {
    if value.is_array() {
        return serde_json::from_value(value).map_err(|error| error.to_string());
    }
    let Value::Object(fields) = value else {
        return Err("managed row must serialize as an object".into());
    };
    let mut values = BTreeMap::new();
    for (name, field) in fields {
        let cell = match tags.get(&name) {
            Some(serde_yaml::Value::Tagged(tagged)) if tagged.tag == FIELD_TAG => {
                let text = tagged.value.as_str().ok_or("expected JSON document text")?;
                ManagedValue::from_json_text(text.to_owned()).map_err(|error| error.to_string())?
            }
            _ => ManagedValue::from(field),
        };
        values.insert(name, cell);
    }
    Ok(ManagedRow { values })
}

impl<'de> Deserialize<'de> for ManagedValue {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Value::deserialize(deserializer).map(Self::from)
    }
}
