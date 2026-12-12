//! Serde helpers for Effect Schema JSON conventions.

use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};

/// Unknown keys of a struct, kept so a decoded value re-encodes without loss.
pub type Extra = Map<String, Value>;

/// `ForwardCompatibleArray` (`C/baseSchemas.ts:165-235`): elements that fail to decode are
/// silently dropped.
pub fn forward_compatible_vec<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned,
{
    let raw = Vec::<Value>::deserialize(deserializer)?;
    Ok(raw
        .into_iter()
        .filter_map(|value| serde_json::from_value(value).ok())
        .collect())
}

/// `Schema.optional(Schema.NullOr(X))`: absent (`None`), explicit `null` (`Some(None)`), or a
/// value. Use with `#[serde(default, skip_serializing_if = "Option::is_none", with = "...")]`.
pub mod nullable {
    use super::*;

    pub fn serialize<S, T>(value: &Option<Option<T>>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
        T: Serialize,
    {
        match value {
            Some(inner) => inner.serialize(serializer),
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
    where
        D: Deserializer<'de>,
        T: Deserialize<'de>,
    {
        Option::<T>::deserialize(deserializer).map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Probe {
        #[serde(default, deserialize_with = "forward_compatible_vec")]
        numbers: Vec<u8>,
        #[serde(default, skip_serializing_if = "Option::is_none", with = "nullable")]
        branch: Option<Option<String>>,
    }

    #[test]
    fn drops_undecodable_elements() {
        let probe: Probe = serde_json::from_value(json!({"numbers":[1,"x",300,2]})).unwrap();
        assert_eq!(probe.numbers, vec![1, 2]);
    }

    #[test]
    fn nullable_keeps_absent_and_null_apart() {
        let absent: Probe = serde_json::from_value(json!({"numbers":[]})).unwrap();
        let null: Probe = serde_json::from_value(json!({"numbers":[],"branch":null})).unwrap();
        let set: Probe = serde_json::from_value(json!({"numbers":[],"branch":"main"})).unwrap();
        assert_eq!(absent.branch, None);
        assert_eq!(null.branch, Some(None));
        assert_eq!(set.branch, Some(Some("main".into())));
        assert_eq!(
            serde_json::to_value(&absent).unwrap(),
            json!({"numbers":[]})
        );
        assert_eq!(
            serde_json::to_value(&null).unwrap(),
            json!({"numbers":[],"branch":null})
        );
    }
}
