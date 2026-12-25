//! Prefixed JSON object framing (`{"schema_version":4,...}` and `{"v":1,...}`) without
//! `#[serde(flatten)]`'s intermediate `Content` buffer.

use serde::de::{self, DeserializeSeed, MapAccess, Visitor};
use serde::ser::{self, SerializeMap, SerializeStruct};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;
use std::marker::PhantomData;
use zeroize::Zeroizing;

pub(crate) fn serialize_with_prefix<S, V, T>(
    key: &'static str,
    value: &V,
    body: &T,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: Serializer,
    V: Serialize,
    T: Serialize,
{
    body.serialize(PrefixedSerializer {
        inner: serializer,
        key,
        value,
    })
}

pub(crate) fn deserialize_with_prefix<'de, D, V, T>(
    deserializer: D,
    field: &'static str,
) -> Result<(V, T), D::Error>
where
    D: Deserializer<'de>,
    V: Deserialize<'de>,
    T: Deserialize<'de>,
{
    deserializer.deserialize_map(PrefixVisitor {
        field,
        marker: PhantomData,
    })
}

struct PrefixedSerializer<'a, S, V> {
    inner: S,
    key: &'static str,
    value: &'a V,
}

impl<S, V> PrefixedSerializer<'_, S, V>
where
    S: Serializer,
{
    fn non_map_error() -> S::Error {
        ser::Error::custom("framed body must serialize as a map or struct")
    }
}

impl<S, V> Serializer for PrefixedSerializer<'_, S, V>
where
    S: Serializer,
    V: Serialize,
{
    type Ok = S::Ok;
    type Error = S::Error;
    type SerializeSeq = ser::Impossible<S::Ok, S::Error>;
    type SerializeTuple = ser::Impossible<S::Ok, S::Error>;
    type SerializeTupleStruct = ser::Impossible<S::Ok, S::Error>;
    type SerializeTupleVariant = ser::Impossible<S::Ok, S::Error>;
    type SerializeMap = S::SerializeMap;
    type SerializeStruct = S::SerializeStruct;
    type SerializeStructVariant = ser::Impossible<S::Ok, S::Error>;

    fn serialize_bool(self, _v: bool) -> Result<Self::Ok, Self::Error> {
        Err(Self::non_map_error())
    }

    fn serialize_i8(self, _v: i8) -> Result<Self::Ok, Self::Error> {
        Err(Self::non_map_error())
    }

    fn serialize_i16(self, _v: i16) -> Result<Self::Ok, Self::Error> {
        Err(Self::non_map_error())
    }

    fn serialize_i32(self, _v: i32) -> Result<Self::Ok, Self::Error> {
        Err(Self::non_map_error())
    }

    fn serialize_i64(self, _v: i64) -> Result<Self::Ok, Self::Error> {
        Err(Self::non_map_error())
    }

    fn serialize_u8(self, _v: u8) -> Result<Self::Ok, Self::Error> {
        Err(Self::non_map_error())
    }

    fn serialize_u16(self, _v: u16) -> Result<Self::Ok, Self::Error> {
        Err(Self::non_map_error())
    }

    fn serialize_u32(self, _v: u32) -> Result<Self::Ok, Self::Error> {
        Err(Self::non_map_error())
    }

    fn serialize_u64(self, _v: u64) -> Result<Self::Ok, Self::Error> {
        Err(Self::non_map_error())
    }

    fn serialize_f32(self, _v: f32) -> Result<Self::Ok, Self::Error> {
        Err(Self::non_map_error())
    }

    fn serialize_f64(self, _v: f64) -> Result<Self::Ok, Self::Error> {
        Err(Self::non_map_error())
    }

    fn serialize_char(self, _v: char) -> Result<Self::Ok, Self::Error> {
        Err(Self::non_map_error())
    }

    fn serialize_str(self, _v: &str) -> Result<Self::Ok, Self::Error> {
        Err(Self::non_map_error())
    }

    fn serialize_bytes(self, _v: &[u8]) -> Result<Self::Ok, Self::Error> {
        Err(Self::non_map_error())
    }

    fn serialize_none(self) -> Result<Self::Ok, Self::Error> {
        Err(Self::non_map_error())
    }

    fn serialize_some<T: ?Sized + Serialize>(self, _value: &T) -> Result<Self::Ok, Self::Error> {
        Err(Self::non_map_error())
    }

    fn serialize_unit(self) -> Result<Self::Ok, Self::Error> {
        Err(Self::non_map_error())
    }

    fn serialize_unit_struct(self, _name: &'static str) -> Result<Self::Ok, Self::Error> {
        Err(Self::non_map_error())
    }

    fn serialize_unit_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        _variant: &'static str,
    ) -> Result<Self::Ok, Self::Error> {
        Err(Self::non_map_error())
    }

    fn serialize_newtype_struct<T: ?Sized + Serialize>(
        self,
        _name: &'static str,
        value: &T,
    ) -> Result<Self::Ok, Self::Error> {
        value.serialize(self)
    }

    fn serialize_newtype_variant<T: ?Sized + Serialize>(
        self,
        _name: &'static str,
        _variant_index: u32,
        _variant: &'static str,
        _value: &T,
    ) -> Result<Self::Ok, Self::Error> {
        Err(Self::non_map_error())
    }

    fn serialize_seq(self, _len: Option<usize>) -> Result<Self::SerializeSeq, Self::Error> {
        Err(Self::non_map_error())
    }

    fn serialize_tuple(self, _len: usize) -> Result<Self::SerializeTuple, Self::Error> {
        Err(Self::non_map_error())
    }

    fn serialize_tuple_struct(
        self,
        _name: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeTupleStruct, Self::Error> {
        Err(Self::non_map_error())
    }

    fn serialize_tuple_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        _variant: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeTupleVariant, Self::Error> {
        Err(Self::non_map_error())
    }

    fn serialize_map(self, len: Option<usize>) -> Result<Self::SerializeMap, Self::Error> {
        let mut map = self
            .inner
            .serialize_map(len.and_then(|count| count.checked_add(1)))?;
        map.serialize_entry(self.key, self.value)?;
        Ok(map)
    }

    fn serialize_struct(
        self,
        name: &'static str,
        len: usize,
    ) -> Result<Self::SerializeStruct, Self::Error> {
        let mut state = self.inner.serialize_struct(name, len.saturating_add(1))?;
        state.serialize_field(self.key, self.value)?;
        Ok(state)
    }

    fn serialize_struct_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        _variant: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeStructVariant, Self::Error> {
        Err(Self::non_map_error())
    }

    fn is_human_readable(&self) -> bool {
        self.inner.is_human_readable()
    }
}

struct PrefixVisitor<V, T> {
    field: &'static str,
    marker: PhantomData<(V, T)>,
}

impl<'de, V, T> Visitor<'de> for PrefixVisitor<V, T>
where
    V: Deserialize<'de>,
    T: Deserialize<'de>,
{
    type Value = (V, T);

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a map")
    }

    fn visit_map<A>(self, map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut prefix = None;
        let body = T::deserialize(de::value::MapAccessDeserializer::new(StripFieldMap {
            map,
            field: self.field,
            prefix: &mut prefix,
        }))?;
        let prefix = prefix.ok_or_else(|| de::Error::missing_field(self.field))?;
        Ok((prefix, body))
    }
}

enum FieldKey<'de> {
    Borrowed(&'de str),
    Owned(Zeroizing<String>),
}

impl FieldKey<'_> {
    fn as_str(&self) -> &str {
        match self {
            Self::Borrowed(text) => text,
            Self::Owned(text) => text,
        }
    }
}

impl<'de> Deserialize<'de> for FieldKey<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct KeyVisitor;

        impl<'de> Visitor<'de> for KeyVisitor {
            type Value = FieldKey<'de>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a field name")
            }

            fn visit_borrowed_str<E: de::Error>(self, value: &'de str) -> Result<Self::Value, E> {
                Ok(FieldKey::Borrowed(value))
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(FieldKey::Owned(Zeroizing::new(value.to_owned())))
            }

            fn visit_string<E: de::Error>(self, value: String) -> Result<Self::Value, E> {
                Ok(FieldKey::Owned(Zeroizing::new(value)))
            }
        }

        deserializer.deserialize_str(KeyVisitor)
    }
}

struct StripFieldMap<'a, A, V> {
    map: A,
    field: &'static str,
    prefix: &'a mut Option<V>,
}

impl<'de, A, V> MapAccess<'de> for StripFieldMap<'_, A, V>
where
    A: MapAccess<'de>,
    V: Deserialize<'de>,
{
    type Error = A::Error;

    fn next_key_seed<K>(&mut self, seed: K) -> Result<Option<K::Value>, Self::Error>
    where
        K: DeserializeSeed<'de>,
    {
        loop {
            let Some(key) = self.map.next_key::<FieldKey<'de>>()? else {
                return Ok(None);
            };
            if key.as_str() == self.field {
                if self.prefix.is_some() {
                    return Err(de::Error::duplicate_field(self.field));
                }
                *self.prefix = Some(self.map.next_value()?);
                continue;
            }
            return match key {
                FieldKey::Borrowed(text) => seed
                    .deserialize(de::value::BorrowedStrDeserializer::<Self::Error>::new(text))
                    .map(Some),
                FieldKey::Owned(text) => seed
                    .deserialize(de::value::StrDeserializer::<Self::Error>::new(&text))
                    .map(Some),
            };
        }
    }

    fn next_value_seed<W>(&mut self, seed: W) -> Result<W::Value, Self::Error>
    where
        W: DeserializeSeed<'de>,
    {
        self.map.next_value_seed(seed)
    }

    fn size_hint(&self) -> Option<usize> {
        self.map.size_hint().map(|len| {
            if self.prefix.is_none() {
                len.saturating_sub(1)
            } else {
                len
            }
        })
    }
}
