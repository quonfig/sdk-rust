//! serde helpers that make derived decoders behave like Go's
//! `encoding/json` on the inputs the delivery contract allows (plan section
//! 6.6).
//!
//! - A JSON `null` leaves the zero value (Go: null is a no-op), where serde
//!   would reject it for a `String`, `bool`, integer or struct.
//! - A struct must come from a JSON object. serde's derive also accepts a
//!   JSON array for a struct; Go does not.
//!
//! Two Go behaviours stay out of contract, because api-delivery and the
//! workspace writer never produce them: duplicate object fields (Go keeps
//! the last, serde rejects) and case-insensitive field names (Go matches
//! `"KEY"` to `key`, serde does not).
//!
//! serde error text can quote the offending value (`invalid type: string
//! "..."`), which may be confidential, so callers never log it; see
//! [`crate::config::DecodeError`].

use std::fmt;
use std::marker::PhantomData;

use serde::de::{self, Deserialize, Deserializer, MapAccess, Visitor};

/// A field that reads JSON `null` (or a missing field, with
/// `#[serde(default)]`) as `T::default()`.
pub(crate) fn null_default<'de, D, T>(d: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Option::<T>::deserialize(d)?.unwrap_or_default())
}

/// A struct read the Go way: from a JSON object, with `null` giving
/// `T::default()` and anything else an error.
#[derive(Debug, Default)]
pub(crate) struct Obj<T>(pub(crate) T);

impl<'de, T> Deserialize<'de> for Obj<T>
where
    T: Deserialize<'de> + Default,
{
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct ObjVisitor<T>(PhantomData<T>);

        impl<'de, T> Visitor<'de> for ObjVisitor<T>
        where
            T: Deserialize<'de> + Default,
        {
            type Value = T;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON object or null")
            }

            fn visit_unit<E: de::Error>(self) -> Result<T, E> {
                Ok(T::default())
            }

            fn visit_none<E: de::Error>(self) -> Result<T, E> {
                Ok(T::default())
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<T, A::Error> {
                T::deserialize(de::value::MapAccessDeserializer::new(map))
            }
        }

        d.deserialize_any(ObjVisitor(PhantomData)).map(Obj)
    }
}

/// A struct field read with [`Obj`] rules.
pub(crate) fn obj<'de, D, T>(d: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Obj::<T>::deserialize(d).map(|o| o.0)
}

/// A pointer-to-struct field (Go `*T`): `null` is `None`, an object is
/// `Some`, anything else an error.
pub(crate) fn obj_opt<'de, D, T>(d: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Option::<Obj<T>>::deserialize(d)?.map(|o| o.0))
}

/// A slice-of-struct field (Go `[]T`): `null` is empty, each element is
/// read with [`Obj`] rules (so a `null` element is `T::default()`).
pub(crate) fn obj_vec<'de, D, T>(d: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Option::<Vec<Obj<T>>>::deserialize(d)?
        .unwrap_or_default()
        .into_iter()
        .map(|o| o.0)
        .collect())
}

/// A Go `[]string`: `null` is empty and a `null` element is `""`.
pub(crate) fn string_vec<'de, D>(d: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Option::<Vec<Option<String>>>::deserialize(d)?
        .unwrap_or_default()
        .into_iter()
        .map(Option::unwrap_or_default)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Debug, Default, Deserialize, PartialEq)]
    struct Inner {
        #[serde(default, deserialize_with = "null_default")]
        name: String,
        #[serde(default, deserialize_with = "null_default")]
        n: i64,
    }

    #[derive(Debug, Default, Deserialize, PartialEq)]
    struct Outer {
        #[serde(default, deserialize_with = "obj")]
        inner: Inner,
        #[serde(default, deserialize_with = "obj_opt")]
        ptr: Option<Inner>,
        #[serde(default, deserialize_with = "obj_vec")]
        list: Vec<Inner>,
        #[serde(default, deserialize_with = "string_vec")]
        strings: Vec<String>,
    }

    fn outer(s: &str) -> Result<Outer, serde_json::Error> {
        serde_json::from_str::<Obj<Outer>>(s).map(|o| o.0)
    }

    #[test]
    fn null_reads_as_the_zero_value() {
        let o = outer(r#"{"inner":{"name":null,"n":null},"ptr":null,"list":null,"strings":null}"#)
            .unwrap();
        assert_eq!(o, Outer::default());
        assert_eq!(outer("null").unwrap(), Outer::default());
    }

    #[test]
    fn null_elements_read_as_zero_values() {
        let o = outer(r#"{"list":[null,{"name":"a"}],"strings":["x",null]}"#).unwrap();
        assert_eq!(
            o.list,
            vec![
                Inner::default(),
                Inner {
                    name: "a".into(),
                    n: 0
                }
            ]
        );
        assert_eq!(o.strings, vec!["x".to_owned(), String::new()]);
    }

    #[test]
    fn pointer_field_is_some_for_an_object() {
        let o = outer(r#"{"ptr":{}}"#).unwrap();
        assert_eq!(o.ptr, Some(Inner::default()));
    }

    #[test]
    fn a_struct_never_comes_from_an_array() {
        assert!(outer(r#"["a",1]"#).is_err());
        assert!(outer(r#"{"inner":["a",1]}"#).is_err());
        assert!(outer(r#"{"list":[["a",1]]}"#).is_err());
        assert!(outer(r#""text""#).is_err());
    }

    #[test]
    fn wrong_scalar_types_fail_like_go() {
        assert!(outer(r#"{"inner":{"n":1.5}}"#).is_err());
        assert!(outer(r#"{"inner":{"n":"1"}}"#).is_err());
        assert!(outer(r#"{"inner":{"name":1}}"#).is_err());
        assert!(outer(r#"{"strings":[1]}"#).is_err());
    }

    #[test]
    fn unknown_fields_are_ignored() {
        let o = outer(r#"{"inner":{"name":"a","extra":{"x":[1]}},"other":true}"#).unwrap();
        assert_eq!(o.inner.name, "a");
    }
}
