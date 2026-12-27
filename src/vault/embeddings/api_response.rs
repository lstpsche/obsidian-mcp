//! Decode one embedding response within the submitted batch shape.
//!
//! The wire byte limit also admits compact values such as repeated zeroes.
//! Check the dimensions while decoding so invalid rows cannot grow a vector
//! beyond the requested shape or allocate rows past the last input.

use serde::de::{DeserializeSeed, Deserializer, Error, IgnoredAny, MapAccess, SeqAccess, Visitor};
use std::fmt;

use super::{MAX_CACHE_DIMENSION, VaultError, VaultResult};

pub(super) fn parse(
    bytes: &[u8],
    count: usize,
    dimension: Option<usize>,
) -> VaultResult<Vec<Vec<f32>>> {
    let mut batch = Batch {
        count,
        dimension,
        failure: None,
    };
    let mut json = serde_json::Deserializer::from_slice(bytes);
    json.deserialize_map(&mut batch)
        .and_then(|vectors| json.end().map(|()| vectors))
        .map_err(|error| {
            if let Some(message) = batch.failure {
                return VaultError::Embedding(message);
            }
            let detail = if error.is_data() {
                "invalid response structure, index or non-numeric value"
            } else {
                "invalid JSON"
            };
            VaultError::Embedding(format!(
                "embedding API returned {detail} at line {} column {}",
                error.line(),
                error.column()
            ))
        })
}

#[derive(serde::Deserialize)]
#[serde(field_identifier, rename_all = "snake_case")]
enum Field {
    Data,
    Index,
    Embedding,
    #[serde(other)]
    Other,
}

struct Batch {
    count: usize,
    dimension: Option<usize>,
    failure: Option<String>,
}

impl Batch {
    // Serde errors can contain provider text. Retain only our own diagnoses.
    fn reject<E: Error>(&mut self, message: impl Into<String>) -> E {
        self.failure = Some(message.into());
        E::custom("invalid embedding response")
    }
}

impl<'de> DeserializeSeed<'de> for &mut Batch {
    type Value = Vec<Vec<f32>>;

    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        d.deserialize_seq(self)
    }
}

impl<'de> Visitor<'de> for &mut Batch {
    type Value = Vec<Vec<f32>>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an embedding response with a data array")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut data = None;
        while let Some(field) = map.next_key()? {
            match field {
                Field::Data if data.is_none() => data = Some(map.next_value_seed(&mut *self)?),
                Field::Data => return Err(A::Error::duplicate_field("data")),
                _ => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        data.ok_or_else(|| self.reject("missing 'data' array in API response"))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut rows: A) -> Result<Self::Value, A::Error> {
        let mut vectors = vec![None; self.count];
        let mut indexed = None;
        let mut received = 0;
        while let Some((index, vector)) = rows.next_element_seed(Row {
            batch: self,
            position: received,
        })? {
            let has_index = index.is_some();
            if indexed
                .replace(has_index)
                .is_some_and(|first| first != has_index)
            {
                return Err(self.reject("embedding API returned mixed indexed and unindexed items"));
            }
            let index = index.unwrap_or(received);
            let Some(slot) = vectors.get_mut(index) else {
                return Err(self.reject(format!(
                    "embedding response index {index} is out of range for {} inputs",
                    self.count
                )));
            };
            *slot = Some(vector);
            received += 1;
        }
        if received != self.count {
            return Err(self.reject(format!(
                "embedding API returned {received} vectors for {} inputs",
                self.count
            )));
        }
        // Exactly one row per input means a duplicate necessarily leaves a gap.
        vectors
            .into_iter()
            .collect::<Option<_>>()
            .ok_or_else(|| self.reject("embedding response indices are not unique and contiguous"))
    }
}

struct Row<'a> {
    batch: &'a mut Batch,
    position: usize,
}

impl<'de> DeserializeSeed<'de> for Row<'_> {
    type Value = (Option<usize>, Vec<f32>);

    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        if self.position >= self.batch.count {
            return Err(self.batch.reject(format!(
                "embedding API returned an extra vector (expected {})",
                self.batch.count
            )));
        }
        d.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for Row<'_> {
    type Value = (Option<usize>, Vec<f32>);

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an object with an embedding array")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut index = None;
        let mut embedding = None;
        while let Some(field) = map.next_key()? {
            match field {
                Field::Index if index.is_none() => index = Some(map.next_value::<Option<usize>>()?),
                Field::Embedding if embedding.is_none() => {
                    embedding = Some(map.next_value_seed(Components(self.batch))?);
                }
                Field::Index => return Err(A::Error::duplicate_field("index")),
                Field::Embedding => return Err(A::Error::duplicate_field("embedding")),
                _ => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        let vector = embedding.ok_or_else(|| {
            self.batch
                .reject("missing 'embedding' array in response item")
        })?;
        Ok((index.flatten(), vector))
    }
}

struct Components<'a>(&'a mut Batch);

impl<'de> DeserializeSeed<'de> for Components<'_> {
    type Value = Vec<f32>;

    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        d.deserialize_seq(self)
    }
}

impl<'de> Visitor<'de> for Components<'_> {
    type Value = Vec<f32>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an array of finite embedding components")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let batch = self.0;
        let limit = batch.dimension.unwrap_or(MAX_CACHE_DIMENSION);
        let mut vector = Vec::with_capacity(batch.dimension.unwrap_or_default());
        // Preserve the original f64-to-f32 rounding for large JSON integers.
        while let Some(value) = seq.next_element::<f64>()? {
            if vector.len() == limit {
                let message = if batch.dimension.is_some() {
                    format!(
                        "embedding dimension mismatch: expected {limit}, got at least {}",
                        limit + 1
                    )
                } else {
                    format!(
                        "embedding dimension is outside supported bounds (1..={MAX_CACHE_DIMENSION})"
                    )
                };
                return Err(batch.reject(message));
            }
            let value = value as f32;
            if !value.is_finite() {
                return Err(batch.reject("non-finite value in embedding vector"));
            }
            vector.push(value);
        }
        if let Some(expected) = batch.dimension
            && vector.len() != expected
        {
            return Err(batch.reject(format!(
                "embedding dimension mismatch: expected {expected}, got {}",
                vector.len()
            )));
        }
        Ok(vector)
    }
}
