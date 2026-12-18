use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// One safely serializable value in a managed database row.
#[derive(Debug, Clone, PartialEq)]
pub struct ManagedValue(ManagedValueKind);

#[derive(Debug, Clone, PartialEq)]
enum ManagedValueKind {
    Legacy(serde_json::Value),
    JsonDocument(Box<str>),
}

impl From<serde_json::Value> for ManagedValue {
    fn from(value: serde_json::Value) -> Self {
        Self::legacy(value)
    }
}

impl ManagedValue {
    /// Constructs a value using the unchanged legacy mapping, where null means SQL NULL.
    pub fn legacy(value: serde_json::Value) -> Self {
        Self(ManagedValueKind::Legacy(value))
    }

    /// Creates a JSON document whose top-level value is null, distinct from SQL NULL.
    /// The target must be a supported JSON column outside the managed row key.
    pub fn json_null() -> Self {
        Self(ManagedValueKind::JsonDocument("null".into()))
    }

    /// Reports whether this value is SQL NULL.
    pub fn is_null(&self) -> bool {
        self.as_legacy().is_some_and(serde_json::Value::is_null)
    }

    /// Borrows the original Serde value, or returns None for an explicit JSON document.
    pub fn as_legacy(&self) -> Option<&serde_json::Value> {
        match &self.0 {
            ManagedValueKind::Legacy(value) => Some(value),
            ManagedValueKind::JsonDocument(_) => None,
        }
    }

    pub(super) fn json_text(&self) -> Option<&str> {
        match &self.0 {
            ManagedValueKind::JsonDocument(text) => Some(text),
            ManagedValueKind::Legacy(_) => None,
        }
    }

    pub(super) fn is_json_null(&self) -> bool {
        self.json_text()
            .is_some_and(|text| text.trim_ascii() == "null")
    }

    /// Validates syntax without losing text that a checked repair or its inverse needs.
    pub(super) fn from_json_text(text: String) -> Result<Self, serde_json::Error> {
        serde_json::from_str::<serde::de::IgnoredAny>(&text)?;
        Ok(Self(ManagedValueKind::JsonDocument(text.into_boxed_str())))
    }
}

/// Column values owned by one managed-row identity.
#[derive(Debug, Clone, PartialEq)]
pub struct ManagedRow {
    /// Values keyed by database column name.
    pub values: BTreeMap<String, ManagedValue>,
}

impl ManagedRow {
    /// Converts a Serde record or a typed managed row, rejecting invalid fields and envelopes.
    pub fn from_serializable<T: Serialize>(value: &T) -> Result<Self, String> {
        let validation = serde_yaml::to_value(value).map_err(|error| error.to_string())?;
        validate_serialized_value(&validation)?;
        let value = serde_json::to_value(value).map_err(|error| error.to_string())?;
        super::wire::from_record(validation, value)
    }

    /// Returns a deterministic row identity for the ordered key columns.
    pub fn identity(&self, key: &[String]) -> Result<String, String> {
        key.iter()
            .map(|column| {
                let value = self
                    .values
                    .get(column)
                    .ok_or_else(|| format!("missing key column '{column}'"))?;
                if value.json_text().is_some() {
                    return Err(format!("key column '{column}' cannot use typed JSON"));
                }
                if value.is_null() {
                    return Err(format!("key column '{column}' cannot be null"));
                }
                Ok(format!(
                    "{column}={}",
                    serde_json::to_string(&value.as_legacy()).map_err(|error| error.to_string())?
                ))
            })
            .collect::<Result<Vec<_>, _>>()
            .map(|parts| parts.join(","))
    }
}

/// Rejects values that JSON canonicalization would otherwise erase or
/// reinterpret, preserving managed-row equality and SQL preconditions.
fn validate_serialized_value(value: &serde_yaml::Value) -> Result<(), String> {
    match value {
        serde_yaml::Value::Number(number)
            if number.as_f64().is_some_and(|value| !value.is_finite()) =>
        {
            Err("managed row numbers must be finite".to_string())
        }
        serde_yaml::Value::Sequence(values) => {
            values.iter().try_for_each(validate_serialized_value)
        }
        serde_yaml::Value::Mapping(values) => values.iter().try_for_each(|(key, value)| {
            if !matches!(key, serde_yaml::Value::String(_)) {
                return Err("managed row objects must use string keys".to_string());
            }
            validate_serialized_value(value)
        }),
        serde_yaml::Value::Tagged(tagged) => validate_serialized_value(&tagged.value),
        _ => Ok(()),
    }
}

/// One complete managed-row declaration for a target table.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ManagedRows {
    /// Desired rows owned by migration history.
    pub rows: Vec<ManagedRow>,
}

impl ManagedRows {
    /// Serializes a collection of records into one managed-row declaration.
    pub fn from_serializable<T: Serialize>(
        rows: impl IntoIterator<Item = T>,
    ) -> Result<Self, String> {
        Ok(Self {
            rows: rows
                .into_iter()
                .map(|row| ManagedRow::from_serializable(&row))
                .collect::<Result<Vec<_>, _>>()?,
        })
    }

    pub(crate) fn row_map(&self, key: &[String]) -> Result<BTreeMap<String, ManagedRow>, String> {
        self.rows
            .iter()
            .cloned()
            .map(|row| Ok((row.identity(key)?, row)))
            .collect()
    }
}
