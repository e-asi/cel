//! Optional `cel-schema` payload validation & version adaptation helpers for
//! cross-node RPC and hot-upgrade state migration.
//!
//! The default `CELACT06` actor RPC fast path remains zero-overhead raw bytes.
//! Callers that need schema-checked cross-version RPC or rolling-upgrade state
//! adaptation can wrap payloads with `encode_checked` / `decode_and_adapt`.
use crate::{decode, encode, Error, Schema, Value};

/// Encode a `Value` after validating it against `schema`.
pub fn encode_checked(schema: &Schema, value: &Value) -> Result<Vec<u8>, Error> {
    schema.validate(value)?;
    encode(value)
}

/// Decode bytes produced under `source_schema` and adapt them into `target_schema`
/// (filling defaults for newly added fields, dropping removed fields, and rejecting
/// incompatible type changes).
pub fn decode_and_adapt(
    source_schema: &Schema,
    target_schema: &Schema,
    bytes: &[u8],
) -> Result<Value, Error> {
    let raw = decode(bytes)?;
    source_schema.adapt(target_schema, &raw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Field, Kind};
    use std::collections::BTreeMap;

    fn schema_v1() -> Schema {
        Schema {
            type_id: 0x0001_0002_0003_0004,
            version: 1,
            fields: vec![
                Field { id: 1, name: "user_id".into(), kind: Kind::U64, default: None },
                Field { id: 2, name: "balance".into(), kind: Kind::I64, default: Some(Value::I64(0)) },
            ],
        }
    }

    fn schema_v2() -> Schema {
        Schema {
            type_id: 0x0001_0002_0003_0004,
            version: 2,
            fields: vec![
                Field { id: 1, name: "user_id".into(), kind: Kind::U64, default: None },
                Field { id: 2, name: "balance".into(), kind: Kind::I64, default: Some(Value::I64(0)) },
                Field { id: 3, name: "tier".into(), kind: Kind::Text, default: Some(Value::Text("free".into())) },
            ],
        }
    }

    #[test]
    fn forward_and_backward_schema_adaptation_round_trip() {
        let v1 = schema_v1();
        let v2 = schema_v2();
        let mut rec = BTreeMap::new();
        rec.insert(1, Value::U64(42));
        rec.insert(2, Value::I64(100));
        let wire = encode_checked(&v1, &Value::Record(rec)).expect("v1 encode");

        let adapted_v2 = decode_and_adapt(&v1, &v2, &wire).expect("v1->v2 adapt");
        let Value::Record(ref m2) = adapted_v2 else { panic!("expected record"); };
        assert_eq!(m2.get(&1), Some(&Value::U64(42)));
        assert_eq!(m2.get(&2), Some(&Value::I64(100)));
        assert_eq!(m2.get(&3), Some(&Value::Text("free".into())));

        let wire_v2 = encode_checked(&v2, &adapted_v2).expect("v2 encode");
        // Version downgrade v2 -> v1 is rejected by monotonic schema evolution policy.
        assert!(matches!(
            decode_and_adapt(&v2, &v1, &wire_v2),
            Err(Error::Incompatible(0))
        ));
        // Same-version v2 -> v2 round-trip succeeds.
        let same_v2 = decode_and_adapt(&v2, &v2, &wire_v2).expect("v2->v2 adapt");
        assert_eq!(same_v2, adapted_v2);
    }

    #[test]
    fn incompatible_field_type_is_rejected() {
        let v1 = schema_v1();
        let bad_v2 = Schema {
            type_id: 0x0001_0002_0003_0004,
            version: 2,
            fields: vec![
                Field { id: 1, name: "user_id".into(), kind: Kind::U64, default: None },
                Field { id: 2, name: "balance".into(), kind: Kind::Text, default: None },
            ],
        };
        let mut rec = BTreeMap::new();
        rec.insert(1, Value::U64(7));
        rec.insert(2, Value::I64(99));
        let wire = encode_checked(&v1, &Value::Record(rec)).unwrap();
        assert!(matches!(
            decode_and_adapt(&v1, &bad_v2, &wire),
            Err(Error::Incompatible(2))
        ));
    }
}
